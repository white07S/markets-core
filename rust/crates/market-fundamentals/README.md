# market-fundamentals

What listed companies filed, and quarterly and annual figures that can be compared and traced to
the filing that states them. The program is `markets-fundamentals`; `markets-api` serves the
result under `/api/fundamentals`.

## What it holds

- **Readers** (`screener`, `sec`): Nasdaq's stock screener, the SEC's ticker map, a company's
  submissions and its company facts. Numbers are kept as the source writes them.
- **Metrics** (`metrics`): the figures served, and the reported tags that state each, in US GAAP
  and IFRS.
- **The period rules** (`normalize`, `accounts`): which fiscal quarter or year a value belongs to.
- **Share splits** (`splits`): what makes share counts and per-share figures comparable over time.
- **Earnings releases** (`documents`, `releases`): the rows of a release's tables, and the fourth
  quarter's earnings per share in them.
- **Files** (`fetch`): the SEC's files at a set pace, each kept as received.
- **The store** (`store`): the schema `fundamentals` beside the reference data (`ref`).

## Commands

```sh
export MARKETS_DATABASE_URL=postgresql://markets@127.0.0.1/markets   # its schema `ref` applied by `markets-engine migrate`
markets-fundamentals migrate
markets-fundamentals universe --day 2026-01-05 --all all.json --tickers company_tickers_exchange.json \
    --on XNAS=nasdaq.json --on XNYS=nyse.json --on XASE=amex.json
markets-fundamentals load --files /srv/fundamentals --user-agent "example-loader/1.0"
```

`load` takes every company not loaded yet; stop it and run it again at any time. `--refresh-days 1`
also takes those last looked at a day ago or longer. `--offline` takes every company and reads the
kept files only: after a change of the metrics or the rules, it rebuilds every figure without a
request. A company whose files were never fetched fails there and stays as it was. `load` exits 1
when a company failed. The SEC allows ten requests a second and asks clients to declare a user
agent; the default is six a second. The first load also fetches the earnings releases it needs, two
or three files each, from www.sec.gov; they never change, so they are fetched once. The connection to the database is not encrypted: use a local
one.

Recording the universe again keeps what still holds. A symbol the SEC gives to another registrant
becomes another security, a symbol on another market another listing of the same security, and the
old listing ends. A symbol gone for more than a week ends too. Days are recorded in order.

## Which value, for which period

A source labels a fact with the fiscal period of the filing it is in, which for a comparative
figure is not the fact's own. These rules read dates instead:

1. **Fiscal years** are the year-long periods the annual reports state, comparatives included, one to
   a label, and whole years between them. A period that only a few facts of a report use is none
   (next year's tax rate). Without an annual report yet, the year end the source states is used. A
   year is named for the calendar year it ends in; one ending in the first two weeks of January,
   for the year before. A company may name its own years otherwise.
2. **A quarter** is the one its last day is nearest to, at most 25 days off, so years of 12, 12, 12
   and 16 weeks fit. After a change of year end, a quarter counts in the newer calendar only.
3. **Reported or subtracted.** A quarter is taken as reported, else by subtracting year-to-date
   amounts (most companies report cash flows for the year to date, and no fourth quarter). Per-share
   figures and share counts are never subtracted. Only amounts of one round of filings are
   subtracted from each other: both as they were new, or both as comparatives a year later. Where
   between two rounds only one of them was restated (a business sold, the year restated and its
   months not yet), `latest` leaves out the round in which they do not match, and with no other
   round there is no figure. `first` takes the first round as it was: a fourth quarter then shows
   the business leave the accounts.
4. **Two bases.** `first` is the value as first known, reported or subtracted; `latest` as last
   restated, dated from the filing that restated it, not from later ones that repeat it. A whole
   year is what an annual report states, where one does. Every version stays in
   `fundamentals.fact`. A value for a period that ends after its filing is a mistaken date, and in
   no figure.
5. **Tags in tiers.** Tags of one tier mean the same; a later tier means something close. As first
   filed, the first filing decides, whatever its tag; as last restated, a later tier is used only
   for a period no earlier tier states. A part of the revenue is not taken for the total: a bank's
   fees beside its interest income are not its revenue; and a tag of the total under which a
   company states less than half of its other revenue tag is on a part.
6. **Currency** is chosen for each fiscal year: the one a company reports in, not one it adds for
   convenience. Nothing is subtracted across a change of it.

7. **Share splits.** A filing's share counts and per-share figures are all on one share basis: after
   a split a company restates those of every earlier period it repeats. Two filings are compared by
   the periods both state; where the count changed and the earnings per share changed inversely, a
   split (a reverse split, a stock dividend, an exchange of shares) lies between them. A figure on
   shares carries `share_factor`: multiply a count by it, divide a per-share figure by it, and it is
   on the basis of the company's newest filing. The module `splits` has the evidence it asks for.

8. **Fourth quarters' earnings per share.** No report has to state them, and the year less three
   quarters is not the fourth: each is on its own average of shares. `load` reads them from the
   earnings release (the 8-K with item 2.02 and its exhibits 99). A release is laid out freely, so it
   is read by what is known: the row with the year's figure, or with the three quarters', to the
   cent, and beside it a number that the year's arithmetic leaves room for. Such a figure is
   `released`, dated from the release. Where none can be read, and the year less its quarters agrees
   with the quarter's income over its shares, that is kept as `estimated`. A filed figure that
   neither sum comes near while the two agree (one filed in cents, or for another quarter) is
   replaced from the release, and only from it. The module `releases` has the rules.

`known_at` is when the last filing behind a figure was accepted. With the basis `first` it gives
what was known at a moment.

## What the figures are not

- Not adjusted for splits in `value`: that is as filed, and `share_factor` adjusts it. A split since
  the newest report is in neither, until a report restates for it. A few small companies' filings
  contradict themselves about a split; theirs may be wrong.
- Not all stated: a fourth quarter's earnings per share marked `estimated` are worked out, and may be
  a few cents off.
- Not complete: a company that states no gross profit has none here, and nothing is estimated. The
  four quarters need not add up to the year: companies restate a year without its quarters.
- Not added up for banks: most state no total revenue, so it is absent, with `net_interest_income`
  and `noninterest_income` in its place.
- Not every company: one that files with another regulator than the SEC (some banks) has a
  listing and no accounts; one that reports once a year has annual figures only.
- In the company's reporting currency, which is not always the one its shares trade in.

## Another market

Companies, securities, listings and their identifiers are in `ref`, whatever the country. A new
market is a universe (a row and its members), a source, the source's key for a company as an
identifier, and its tags in `metrics`. No table changes.
