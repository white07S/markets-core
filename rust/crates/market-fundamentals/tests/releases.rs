//! Fourth quarters' earnings per share from the releases of made-up companies.
#![expect(clippy::unwrap_used, reason = "the helpers of these tests may panic")]

use std::collections::BTreeMap;

use market_fundamentals::accounts::{self, Accounts, Derivation};
use market_fundamentals::documents::{self, Row};
use market_fundamentals::releases::{self, Document, Known, Stated};
use market_fundamentals::sec;
use market_fundamentals::splits::Average;

/// A year of 1.50 after 0.30, 0.35 and 0.40, after one of 1.20: about 0.45 is left.
fn known() -> Known {
    Known {
        year: Stated::exactly(1.50),
        quarters: [0.30, 0.35, 0.40].map(|q| Some(Stated::exactly(q))),
        before: Some(Stated::exactly(1.20)),
        expected: vec![0.45, 0.46],
        alike: false,
    }
}

fn html(rows: &[&[&str]]) -> String {
    let row = |cells: &&[&str]| {
        let cells: String = cells.iter().map(|cell| format!("<td>{cell}</td>")).collect();
        format!("<tr>{cells}</tr>")
    };
    let rows: String = rows.iter().map(row).collect();
    format!("<html><body><p>Results</p><table>{rows}</table></body></html>")
}

fn figure_in(pages: &[String]) -> Option<f64> {
    figure(&known(), pages, true)
}

fn figure(known: &Known, pages: &[String], own: bool) -> Option<f64> {
    let documents: Vec<Document> = pages
        .iter()
        .map(|page| Document {
            rows: documents::rows(page.as_bytes()),
            own,
        })
        .collect();
    releases::read(known, Average::Diluted, &documents).map(|(_, number)| number.value)
}

#[test]
fn the_quarter_stands_where_the_years_figure_says() {
    // Quarters before years, the year under way first; dollar signs and brackets in cells of their own.
    let usual = [
        "Diluted", "", "$", "0.47", "", "$", "(0.10", ")", "$", "1.50", "", "$", "1.20", "",
    ];
    assert_eq!(
        figure_in(&[html(&[&["Earnings per share:"], &usual])]),
        Some(0.47)
    );
    // The year before first, years before quarters, and a change in per cent between them.
    assert_eq!(
        figure_in(&[html(&[&["Diluted", "(.10)", ".47", "1.20", "1.50"]])]),
        Some(0.47)
    );
    assert_eq!(
        figure_in(&[html(&[&["Diluted", "1.50", "1.20", "0.47", "(0.10)"]])]),
        Some(0.47)
    );
    assert_eq!(
        figure_in(&[html(&[&[
            "Diluted", "0.47", "0.41", "14.6%", "1.50", "1.20", "25.0", "%"
        ]])]),
        Some(0.47)
    );
    // The third quarter between, or even first.
    for row in [
        ["Diluted", "0.47", "0.40", "0.41", "1.50", "1.20"],
        ["Diluted", "0.40", "0.47", "0.41", "1.50", "1.20"],
    ] {
        assert_eq!(figure_in(&[html(&[&row])]), Some(0.47));
    }
}

#[test]
fn the_quarter_stands_next_to_the_three_known_ones() {
    for row in [
        ["Diluted EPS", "0.47", "0.40", "0.35", "0.30", "0.41"],
        ["Diluted EPS", "0.41", "0.30", "0.35", "0.40", "0.47"],
    ] {
        assert_eq!(figure_in(&[html(&[&row])]), Some(0.47));
    }
    // The next quarter's release still shows it, with a newer quarter before it.
    let later = html(&[&["Diluted EPS", "0.52", "0.47", "0.40", "0.35", "0.30"]]);
    assert_eq!(figure(&known(), &[later], false), Some(0.47));
}

#[test]
fn a_table_of_the_quarter_beside_one_of_the_year_is_read_in_the_same_column() {
    let page = html(&[
        &["Three months ended", "2024", "2023"],
        &["Diluted earnings per share", "0.47", "0.41"],
        &["Year ended", "2024", "2023"],
        &["Diluted earnings (loss) per share", "1.50", "1.20"],
    ]);
    assert_eq!(figure_in(std::slice::from_ref(&page)), Some(0.47));
    // In the release of the next quarter, such a table is of that quarter.
    assert_eq!(figure(&known(), &[page], false), None);
}

#[test]
fn a_figure_the_company_adjusts_is_not_taken() {
    let page = html(&[
        &[
            "Adjusted diluted earnings per share",
            "0.46",
            "0.43",
            "1.50",
            "1.20",
        ],
        &["Diluted, excluding items", "0.46", "0.43", "1.50", "1.20"],
        &["Basic", "0.46", "0.43", "1.50", "1.20"],
    ]);
    assert_eq!(figure_in(&[page]), None);
    // Nor one that the year leaves no room for, whatever its place.
    let page = html(&[&["Diluted", "0.85", "0.43", "1.50", "1.20"]]);
    assert_eq!(figure_in(&[page]), None);
}

#[test]
fn a_heading_says_which_average_the_rows_under_it_are_on() {
    let page = html(&[
        &["Basic earnings per share"],
        &["Net income", "0.48", "0.42", "1.50", "1.20"],
        &["Diluted earnings per share"],
        &["Net income", "0.47", "0.41", "1.50", "1.20"],
    ]);
    assert_eq!(figure_in(&[page]), Some(0.47));
}

#[test]
fn a_plain_text_is_read_by_its_columns() {
    let page = "
                                     Three Months Ended      Year Ended
Net income per share:
  Basic ..........................   $ 0.48   $ (0.10)   $ 1.53   $  1.22
  Diluted ........................   $ 0.47   $ (0.10)   $ 1.50   $  1.20
Shares used                          10,500     10,100   10,400    10,050
";
    assert_eq!(figure_in(&[page.to_owned()]), Some(0.47));
    let rows = documents::rows(page.as_bytes());
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].label, "Diluted");
    assert_eq!(rows[1].numbers[1].value, -0.10);
}

#[test]
fn a_dash_is_zero_and_a_lone_bracket_is_a_minus() {
    let page = html(&[&[
        "Diluted ($",
        "0.04",
        ")",
        "—",
        "-",
        "$ (1.50",
        ")",
        "0.5%",
        "12",
        "7.25 (a)",
    ]]);
    let numbers: Vec<f64> = documents::rows(page.as_bytes())[0]
        .numbers
        .iter()
        .map(|number| number.value)
        .collect();
    assert_eq!(numbers, [-0.04, 0.0, 0.0, -1.50, 7.25]);
}

#[test]
fn the_index_page_lists_types_and_names() {
    let index = r#"<table><tr><th>Seq</th><th>Description</th><th>Document</th><th>Type</th><th>Size</th></tr>
        <tr><td>1</td><td>8-K</td><td><a href="/ix?doc=/x/a8k.htm">a8k.htm</a> <span>iXBRL</span></td><td>8-K</td><td>1</td></tr>
        <tr><td>2</td><td>RELEASE</td><td><a href="/x/ex99-1.htm">ex99-1.htm</a></td><td>EX-99.1</td><td>1</td></tr>
        <tr><td>3</td><td></td><td>../../x.htm</td><td>EX-99.2</td><td>1</td></tr></table>"#;
    let listed = documents::listed(index);
    assert_eq!(
        listed,
        [("8-K", "a8k.htm"), ("EX-99.1", "ex99-1.htm")]
            .map(|(kind, name)| (kind.to_owned(), name.to_owned()))
    );
}

/// A company's reports of 2024: three quarters and the year, its 8-K, and what `more` adds.
fn company(more: &str) -> (String, sec::Submissions) {
    let periods = [
        ("2024-03-31", "2024-01-01", "01", "10-Q", "2024-05-02", 30, "0.30"),
        ("2024-06-30", "2024-04-01", "02", "10-Q", "2024-08-02", 35, "0.35"),
        ("2024-09-30", "2024-07-01", "03", "10-Q", "2024-11-02", 40, "0.40"),
        (
            "2024-12-31",
            "2024-01-01",
            "05",
            "10-K",
            "2025-02-20",
            150,
            "1.50",
        ),
    ];
    let facts = |value: &dyn Fn(i32, &str) -> String| {
        let each = periods.iter().map(|(end, start, n, form, filed, income, eps)| {
            format!(
                r#"{{"start":"{start}","end":"{end}","val":{},"accn":"0099990001-24-0000{n}","form":"{form}","filed":"{filed}"}}"#,
                value(*income, eps)
            )
        });
        each.collect::<Vec<_>>().join(",")
    };
    let facts = format!(
        r#"{{"facts":{{"us-gaap":{{
            "NetIncomeLoss":{{"label":null,"units":{{"USD":[{},{{"start":"2024-01-01","end":"2024-09-30","val":105,"accn":"0099990001-24-000003","form":"10-Q","filed":"2024-11-02"}},
                {{"start":"2023-01-01","end":"2023-12-31","val":120,"accn":"0099990001-24-000005","form":"10-K","filed":"2025-02-20"}}]}}}},
            "WeightedAverageNumberOfDilutedSharesOutstanding":{{"label":null,"units":{{"shares":[{}]}}}},
            "EarningsPerShareDiluted":{{"label":null,"units":{{"USD/shares":[{}{more}]}}}}}}}}}}"#,
        facts(&|income, _| income.to_string()),
        facts(&|_, _| "100".to_owned()),
        facts(&|_, eps| eps.to_owned()),
    );
    let submissions = r#"{"name":"Zephyr Example Inc.","fiscalYearEnd":"1231","filings":{"files":[],"recent":{
        "accessionNumber":["0099990001-24-000004","0099990001-24-000005"],"filingDate":["2025-01-30","2025-02-20"],
        "reportDate":["2025-01-30","2024-12-31"],"acceptanceDateTime":["2025-01-30T21:01:00.000Z","2025-02-20T21:01:00.000Z"],
        "form":["8-K","10-K"],"items":["2.02,9.01",""],"primaryDocument":["8k.htm","k.htm"]}}}"#;
    (facts, serde_json::from_str(submissions).unwrap())
}

/// The fourth quarter's diluted earnings per share on both bases, given the release's rows.
fn fourth(more: &str, release: Option<&str>) -> Vec<(String, Derivation)> {
    let (facts, submissions) = company(more);
    let facts = sec::company_facts(facts.as_bytes()).unwrap();
    let filings = submissions.filings.recent.filings().collect();
    let mut accounts: Accounts<'_> = accounts::read(&facts, &submissions, filings);
    let documents: BTreeMap<usize, Vec<Vec<Row>>> = releases::wanted(&accounts)
        .into_iter()
        .filter_map(|rank| Some((rank, vec![documents::rows(release?.as_bytes())])))
        .collect();
    releases::fill(&mut accounts, &documents);
    accounts
        .figures
        .iter()
        .filter(|f| f.metric.name == "eps_diluted" && f.figure.quarter == 4)
        .map(|f| (f.figure.value.to_string(), f.derivation))
        .collect()
}

#[test]
fn a_quarter_no_report_states_is_read_else_estimated() {
    let release = html(&[&["Diluted", "0.46", "0.41", "1.50", "1.20"]]);
    assert_eq!(
        fourth("", Some(&release)),
        [
            ("0.46".to_owned(), Derivation::Released),
            ("0.46".to_owned(), Derivation::Released)
        ]
    );
    for release in [None, Some("<p>Results to follow.</p>")] {
        assert_eq!(
            fourth("", release),
            [
                ("0.45".to_owned(), Derivation::Estimated),
                ("0.45".to_owned(), Derivation::Estimated)
            ]
        );
    }
}

/// The quarters were restated since, so that the year less them is far from the fourth: its place,
/// with the years before and after where they belong, says so all the same.
#[test]
fn a_figure_proven_by_its_place_is_taken_far_from_the_sums() {
    let before = r#",{"start":"2023-01-01","end":"2023-12-31","val":1.20,"accn":"0099990001-24-000005","form":"10-K","filed":"2025-02-20"}"#;
    let release = html(&[&["Diluted", "0.37", "0.41", "1.50", "1.20"]]);
    assert_eq!(
        fourth(before, Some(&release)),
        vec![("0.37".to_owned(), Derivation::Released); 2]
    );
}

#[test]
fn a_quarter_filed_soundly_stays_and_one_that_cannot_be_is_read() {
    let filed = |value: &str| {
        format!(
            r#",{{"start":"2024-10-01","end":"2024-12-31","val":{value},"accn":"0099990001-24-000005","form":"10-K","filed":"2025-02-20"}}"#
        )
    };
    let release = html(&[&["Diluted", "0.46", "0.41", "1.50", "1.20"]]);
    let on_both = |value: &str, derivation| vec![(value.to_owned(), derivation); 2];
    assert_eq!(
        fourth(&filed("0.44"), Some(&release)),
        on_both("0.44", Derivation::Reported)
    );
    assert_eq!(
        fourth(&filed("460"), Some(&release)),
        on_both("0.46", Derivation::Released)
    );
    // Without a release that can be read, what is filed stays, and nothing is made up.
    assert_eq!(fourth(&filed("460"), None), on_both("460", Derivation::Reported));
}
