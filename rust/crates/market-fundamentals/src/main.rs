//! `markets-fundamentals`: see `USAGE`.

use std::collections::{BTreeMap, VecDeque};
use std::env;
use std::error::Error;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};

use market_fundamentals::fetch::{FetchError, Files};
use market_fundamentals::store::{self, Catalog, Company, Member, Reading, Which};
use market_fundamentals::{accounts, documents, releases, screener, sec};
use postgres::{Client, NoTls};
use sha2::{Digest, Sha256};

const USAGE: &str = "usage: markets-fundamentals migrate
       markets-fundamentals universe --day YYYY-MM-DD --all FILE --tickers FILE [--on MIC=FILE]...
       markets-fundamentals load --files DIR [--only CIK,CIK] [--limit N] [--refresh-days N]
                                 [--workers N] [--per-second N] [--user-agent NAME] [--offline]
MARKETS_DATABASE_URL names the database, which holds the reference-data schema already.
  universe  records the screener's download (--all, and one per market as --on XNAS=FILE) and the
            SEC's company_tickers_exchange.json as the universe us-listed
  load      fetches each due company's facts and submissions from the SEC, keeps them in DIR, and
            stores its filings, facts and figures; it can be stopped and run again at any time.
            --offline instead rebuilds every company from the kept files, after a change of the
            metrics or the rules. It exits 1 when a company failed";

type Outcome<T> = Result<T, Box<dyn Error>>;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let (command, options) = match args.split_first() {
        Some((command, rest)) => (command.as_str(), Options::read(rest)),
        None => ("", Ok(Options::default())),
    };
    let result = match (command, options) {
        (_, Err(error)) => Err(error),
        ("migrate", Ok(_)) => connect().and_then(|mut client| Ok(store::migrate(&mut client)?)),
        ("universe", Ok(options)) => universe(&options),
        ("load", Ok(options)) => load(&options),
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("markets-fundamentals: {}", chain(error.as_ref()));
            ExitCode::FAILURE
        }
    }
}

/// An error with what caused it: PostgreSQL's reason is in the cause.
fn chain(error: &dyn Error) -> String {
    let mut text = error.to_string();
    let mut cause = error.source();
    while let Some(next) = cause {
        text = format!("{text}: {next}");
        cause = next.source();
    }
    text
}

/// The command's options, by name; a repeated one keeps every value.
#[derive(Default)]
struct Options(BTreeMap<String, Vec<String>>);

impl Options {
    fn read(args: &[String]) -> Outcome<Self> {
        const KNOWN: [&str; 11] = [
            "day",
            "all",
            "on",
            "tickers",
            "files",
            "only",
            "limit",
            "refresh-days",
            "workers",
            "per-second",
            "user-agent",
        ];
        let mut options = Self::default();
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let name = arg
                .strip_prefix("--")
                .ok_or_else(|| format!("unexpected argument {arg:?}\n{USAGE}"))?;
            let value = if name == "offline" {
                String::new()
            } else if KNOWN.contains(&name) {
                args.next()
                    .ok_or_else(|| format!("--{name} needs a value"))?
                    .clone()
            } else {
                return Err(format!("unknown option --{name}\n{USAGE}").into());
            };
            options.0.entry(name.to_owned()).or_default().push(value);
        }
        Ok(options)
    }

    fn get(&self, name: &str) -> Option<&str> {
        self.0.get(name)?.last().map(String::as_str)
    }

    fn required(&self, name: &str) -> Outcome<&str> {
        self.get(name)
            .ok_or_else(|| format!("--{name} is required").into())
    }

    fn number<T: std::str::FromStr>(&self, name: &str) -> Outcome<Option<T>> {
        self.get(name)
            .map(|text| {
                text.parse()
                    .map_err(|_| format!("--{name}: {text:?} is not a number in range").into())
            })
            .transpose()
    }
}

fn connect() -> Outcome<Client> {
    let url = env::var("MARKETS_DATABASE_URL").map_err(|_| "MARKETS_DATABASE_URL is not set")?;
    Ok(Client::connect(&url, NoTls)?)
}

fn digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

fn universe(options: &Options) -> Outcome<()> {
    let day = options.required("day")?.parse()?;
    let all = fs::read(options.required("all")?)?;
    let map = fs::read(options.required("tickers")?)?;
    let tickers = sec::tickers(&map)?;
    let mut mics: BTreeMap<String, String> = BTreeMap::new();
    for pair in options.0.get("on").into_iter().flatten() {
        let (mic, file) = pair.split_once('=').ok_or("--on takes MIC=FILE")?;
        if !store::is_market(mic) {
            return Err(format!("--on: {mic:?} is not a market of this universe").into());
        }
        for row in screener::parse(&fs::read(file)?)? {
            mics.insert(row.symbol, mic.to_owned());
        }
    }
    let (mut members, mut unplaced, mut unmapped) = (Vec::new(), Vec::new(), Vec::new());
    for row in screener::parse(&all)? {
        let registrant = screener::sec_tickers(&row.symbol)
            .into_iter()
            .find_map(|ticker| tickers.get(&ticker));
        // A symbol no market's list has: where the SEC says it trades.
        let named = registrant.and_then(|r| match r.exchange.as_deref() {
            Some("Nasdaq") => Some("XNAS"),
            Some("NYSE") => Some("XNYS"),
            Some("CBOE") => Some("BATS"),
            _ => None,
        });
        let Some(mic) = mics
            .get(&row.symbol)
            .map(String::as_str)
            .or(named)
            .map(str::to_owned)
        else {
            unplaced.push(row.symbol);
            continue;
        };
        if registrant.is_none() {
            unmapped.push(row.symbol.clone());
        }
        members.push(Member {
            row,
            mic,
            company: registrant.map(|r| (r.cik.clone(), r.name.clone())),
        });
    }
    store::record_universe(&mut connect()?, &members, day, (&digest(&all), &digest(&map)))?;
    println!(
        "recorded {} symbols; without a market, not recorded: {unplaced:?}; without an SEC registrant: {unmapped:?}",
        members.len()
    );
    Ok(())
}

/// The counts of a load, shared by its workers.
#[derive(Default)]
struct Tally {
    loaded: AtomicUsize,
    empty: AtomicUsize,
    failed: AtomicUsize,
    facts: AtomicUsize,
    unread: AtomicUsize,
}

fn add(counter: &AtomicUsize, n: usize) -> usize {
    counter.fetch_add(n, Ordering::Relaxed).saturating_add(n)
}

fn load(options: &Options) -> Outcome<()> {
    let files = Files::new(
        "https://data.sec.gov",
        "https://www.sec.gov",
        &PathBuf::from(options.required("files")?),
        options.get("user-agent").unwrap_or("fundamentals-loader/0.1"),
        options.number("per-second")?.unwrap_or(6),
        options.get("offline").is_some(),
    );
    let which = match options.get("only") {
        Some(list) => Which::Only(
            list.split(',')
                .map(|c| {
                    c.trim()
                        .parse()
                        .map(sec::cik)
                        .map_err(|_| format!("--only: {c:?} is not a CIK"))
                })
                .collect::<Result<_, _>>()?,
        ),
        None if files.offline() => Which::All,
        None => Which::Due(options.number("refresh-days")?),
    };
    let mut client = connect()?;
    let due = store::companies(&mut client, &which, options.number("limit")?.unwrap_or(i64::MAX))?;
    if let Which::Only(keys) = &which
        && let Some(missing) = keys
            .iter()
            .find(|key| !due.iter().any(|company| company.cik == **key))
    {
        return Err(format!("--only: no company of the universe has the CIK {missing}").into());
    }
    let total = due.len();
    println!("{total} companies to load");
    let queue = Mutex::new(VecDeque::from(due));
    let (catalog, tally, refused) = (
        Catalog::read(&mut client)?,
        Tally::default(),
        AtomicBool::new(false),
    );
    drop(client);
    std::thread::scope(|scope| -> Outcome<()> {
        let workers: Vec<_> = (0..options.number::<usize>("workers")?.unwrap_or(4).clamp(1, 16))
            .map(|_| {
                scope.spawn(|| {
                    work(&queue, &files, &catalog, &tally, &refused, total).map_err(|e| chain(e.as_ref()))
                })
            })
            .collect();
        for worker in workers {
            worker.join().map_err(|_| "a worker panicked")??;
        }
        Ok(())
    })?;
    let read = |counter: &AtomicUsize| counter.load(Ordering::Relaxed);
    println!(
        "done: {} loaded, {} without facts, {} failed, {} facts read, {} numbers not readable",
        read(&tally.loaded),
        read(&tally.empty),
        read(&tally.failed),
        read(&tally.facts),
        read(&tally.unread)
    );
    if refused.load(Ordering::Relaxed) {
        return Err(
            "the SEC refused further requests; the rest stays due: run the command again later".into(),
        );
    }
    match read(&tally.failed) {
        0 => Ok(()),
        failed => Err(format!("{failed} companies failed, for the reasons above").into()),
    }
}

fn work(
    queue: &Mutex<VecDeque<Company>>,
    files: &Files,
    catalog: &Catalog,
    tally: &Tally,
    refused: &AtomicBool,
    total: usize,
) -> Outcome<()> {
    let mut client = connect()?;
    while !refused.load(Ordering::Relaxed) {
        let Some(company) = queue.lock().unwrap_or_else(PoisonError::into_inner).pop_front() else {
            break;
        };
        match one(&mut client, files, catalog, &company, tally) {
            Ok(0) => drop(add(&tally.empty, 1)),
            Ok(_) => drop(add(&tally.loaded, 1)),
            Err(error) => {
                if matches!(error.downcast_ref(), Some(FetchError::Refused(_))) {
                    refused.store(true, Ordering::Relaxed);
                    break;
                }
                add(&tally.failed, 1);
                let why = chain(error.as_ref());
                eprintln!("CIK {}: {why}", company.cik);
                // Offline says nothing of the source: the company stays as it was.
                if !files.offline() {
                    store::failed(&mut client, &company, &why)?;
                }
            }
        }
        let done = [&tally.loaded, &tally.empty, &tally.failed]
            .iter()
            .map(|c| c.load(Ordering::Relaxed))
            .sum::<usize>();
        if done.is_multiple_of(100) {
            println!(
                "{done} of {total} companies, {} facts",
                tally.facts.load(Ordering::Relaxed)
            );
        }
    }
    Ok(())
}

/// Loads one company; the number of its facts.
fn one(
    client: &mut Client,
    files: &Files,
    catalog: &Catalog,
    company: &Company,
    tally: &Tally,
) -> Outcome<usize> {
    let listed = files
        .get(&format!("submissions/CIK{}.json", company.cik))?
        .ok_or("the SEC has no submissions file")?;
    let submissions: sec::Submissions = serde_json::from_slice(&listed)?;
    let mut filings: Vec<sec::Filing> = submissions.filings.recent.filings().collect();
    for page in &submissions.filings.files {
        // Structured facts start in 2009: older pages have no filing that states one.
        if page.to.year() >= 2009 {
            if !page.is_of(&company.cik) {
                return Err(format!("unexpected name of an older page: {:?}", page.name).into());
            }
            let older = files
                .get(&format!("submissions/{}", page.name))?
                .ok_or("an older page of submissions is missing")?;
            filings.extend(serde_json::from_slice::<sec::Columns>(&older)?.filings());
        }
    }
    let bytes = files.get(&format!("api/xbrl/companyfacts/CIK{}.json", company.cik))?;
    let facts = bytes
        .as_deref()
        .map(sec::company_facts)
        .transpose()?
        .unwrap_or_default();
    let labels = facts
        .facts
        .iter()
        .flat_map(|(taxonomy, concepts)| {
            concepts
                .iter()
                .map(move |(tag, c)| ((taxonomy.as_str(), tag.as_str()), c.label.as_deref()))
        })
        .collect();
    let mut accounts = accounts::read(&facts, &submissions, filings);
    let mut documents = BTreeMap::new();
    for rank in releases::wanted(&accounts) {
        if let Some(filing) = accounts.filings.get(rank) {
            documents.insert(rank, release(files, company, filing)?);
        }
    }
    releases::fill(&mut accounts, &documents);
    let reading = Reading {
        accounts,
        labels,
        year_end: submissions.fiscal_year_end.as_deref(),
        digest: digest(bytes.as_deref().unwrap_or_default()),
        fetched: !files.offline(),
    };
    store::store(client, catalog, company, &reading)?;
    let count = reading.accounts.facts.len();
    add(&tally.facts, count);
    add(&tally.unread, reading.accounts.unread);
    Ok(count)
}

/// The rows of a release's documents: its press releases and their like (exhibits 99), or its main
/// document where it has none. One that cannot be had now is left out, and had another night.
fn release(files: &Files, company: &Company, filing: &sec::Filing) -> Outcome<Vec<Vec<documents::Row>>> {
    const MOST: usize = 4;
    let folder = format!(
        "Archives/edgar/data/{}/{}",
        company.cik.trim_start_matches('0'),
        filing.accession.replace('-', "")
    );
    let fetch = |name: &str| match files.once(&format!("{folder}/{name}")) {
        Ok(bytes) => Ok(bytes.unwrap_or_default()),
        Err(FetchError::Failed(why)) => {
            eprintln!("CIK {}: a release: {why}", company.cik);
            Ok(Vec::new())
        }
        Err(FetchError::NotKept(_)) => Ok(Vec::new()),
        Err(error @ (FetchError::Refused(_) | FetchError::Kept(_))) => Err(error),
    };
    let index = fetch(&format!("{}-index.htm", filing.accession))?;
    let listed = documents::listed(&String::from_utf8_lossy(&index));
    let of = |kind: &str| -> Vec<&str> {
        listed
            .iter()
            .filter(|(k, name)| {
                let name = name.to_lowercase();
                k.starts_with(kind) && [".htm", ".html", ".txt"].iter().any(|end| name.ends_with(end))
            })
            .map(|(_, name)| name.as_str())
            .take(MOST)
            .collect()
    };
    let exhibits = of("EX-99");
    let names = if exhibits.is_empty() { of("8-K") } else { exhibits };
    names
        .into_iter()
        .map(|name| Ok(documents::rows(&fetch(name)?)))
        .collect()
}
