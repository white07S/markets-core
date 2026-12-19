//! A release published as `markets-archive` publishes it: the event rows of its batches as
//! Parquet, one file per table and UTC day, in a bucket held in memory, and recorded in the
//! store's manifest. The columns are those of the publisher's files, checked against the files
//! DuckDB writes (`rust/crates/market-archive/tests/fixtures`).

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use market_archive::Objects;
use parquet::basic::{Compression, ZstdLevel};
use parquet::data_type::{ByteArray, ByteArrayType, Int64Type};
use parquet::file::properties::WriterProperties;
use parquet::file::reader::{FileReader, SerializedFileReader};
use parquet::file::writer::SerializedFileWriter;
use parquet::schema::parser::parse_message_type;
use postgres::Client;
use sha2::{Digest, Sha256};

use super::Result;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Int,
    Text,
    Flags,
    Digest,
    Time,
}

const EVENT: &[(&str, Kind)] = &[
    ("chunk_time", Kind::Time),
    ("batch_id", Kind::Int),
    ("feed_id", Kind::Text),
    ("series_id", Kind::Int),
    ("file_version_id", Kind::Int),
    ("line", Kind::Int),
    ("raw_line", Kind::Text),
    ("source_sequence", Kind::Text),
    ("scheme", Kind::Text),
    ("instrument", Kind::Text),
    ("received_ns", Kind::Int),
    ("distributed_ns", Kind::Int),
];
const QUOTE: &[(&str, Kind)] = &[
    ("bid", Kind::Text),
    ("bid_unit", Kind::Text),
    ("bid_notation", Kind::Text),
    ("bid_size", Kind::Text),
    ("offer", Kind::Text),
    ("offer_unit", Kind::Text),
    ("offer_notation", Kind::Text),
    ("offer_size", Kind::Text),
];
const TRADE: &[(&str, Kind)] = &[
    ("published_ns", Kind::Int),
    ("executed_ns", Kind::Int),
    ("execution_mic", Kind::Text),
    ("lifecycle", Kind::Text),
    ("transaction_id", Kind::Text),
    ("flags", Kind::Flags),
    ("price", Kind::Text),
    ("price_unit", Kind::Text),
    ("notation", Kind::Text),
    ("missing_price", Kind::Text),
    ("quantity", Kind::Text),
    ("notional", Kind::Text),
    ("notional_currency", Kind::Text),
    ("line_digest", Kind::Digest),
];

/// Each event table and its columns, in the order the publisher writes them.
fn tables() -> Vec<(&'static str, Vec<(&'static str, Kind)>)> {
    let quotes = [EVENT, QUOTE].concat();
    let trades = [EVENT, TRADE].concat();
    let late = [EVENT, QUOTE, TRADE, &[("stream", Kind::Text)]].concat();
    vec![
        ("quote_events", quotes),
        ("trade_reports", trades),
        ("late_events", late),
    ]
}

/// The columns of the DuckDB-written fixture of `table`.
fn fixture_columns(table: &str) -> Result<Vec<String>> {
    let path = format!(
        "{}/../market-archive/tests/fixtures/{table}.parquet",
        env!("CARGO_MANIFEST_DIR")
    );
    let reader = SerializedFileReader::new(std::fs::File::open(path)?)?;
    let schema = reader.metadata().file_metadata().schema_descr();
    Ok(schema
        .root_schema()
        .get_fields()
        .iter()
        .map(|field| field.name().to_owned())
        .collect())
}

/// A cell of one row read from the store.
enum Cell {
    Int(Option<i64>),
    Text(Option<String>),
    Texts(Option<Vec<String>>),
    Bytes(Option<Vec<u8>>),
}

fn select(name: &str, kind: Kind) -> String {
    match kind {
        Kind::Int => format!("{name}::bigint"),
        Kind::Text => format!("{name}::text"),
        Kind::Flags => format!("{name}::text[]"),
        Kind::Digest => format!("{name}::bytea"),
        Kind::Time => format!("(extract(epoch FROM {name}) * 1000000)::bigint"),
    }
}

fn schema(columns: &[(&str, Kind)]) -> String {
    let fields: Vec<String> = columns
        .iter()
        .map(|(name, kind)| match kind {
            Kind::Int => format!("optional int64 {name} (INTEGER(64,true));"),
            Kind::Time => format!("optional int64 {name} (TIMESTAMP(MICROS,true));"),
            Kind::Text => format!("optional binary {name} (STRING);"),
            Kind::Digest => format!("optional binary {name};"),
            Kind::Flags => format!(
                "optional group {name} (LIST) {{ repeated group list {{ optional binary element (STRING); }} }}"
            ),
        })
        .collect();
    format!("message duckdb_schema {{ {} }}", fields.join(" "))
}

/// The rows as a Parquet file with ZSTD compression, as the publisher writes it.
fn parquet(columns: &[(&str, Kind)], rows: &[Vec<Cell>]) -> Result<Vec<u8>> {
    let schema = Arc::new(parse_message_type(&schema(columns))?);
    let properties = Arc::new(
        WriterProperties::builder()
            .set_compression(Compression::ZSTD(ZstdLevel::default()))
            .build(),
    );
    let mut writer = SerializedFileWriter::new(Vec::new(), schema, properties)?;
    let mut group = writer.next_row_group()?;
    for index in 0..columns.len() {
        let mut column = group.next_column()?.ok_or("fewer columns than the schema")?;
        let cells = rows.iter().map(|row| &row[index]);
        match columns[index].1 {
            Kind::Int | Kind::Time => {
                let (mut values, mut defs) = (Vec::new(), Vec::new());
                for cell in cells {
                    let Cell::Int(value) = cell else {
                        return Err("not an integer".into());
                    };
                    defs.push(i16::from(value.is_some()));
                    values.extend(value);
                }
                column
                    .typed::<Int64Type>()
                    .write_batch(&values, Some(&defs), None)?;
            }
            Kind::Flags => {
                let (mut values, mut defs, mut reps) = (Vec::new(), Vec::new(), Vec::new());
                for cell in cells {
                    let Cell::Texts(list) = cell else {
                        return Err("not a list".into());
                    };
                    match list {
                        None => {
                            defs.push(0);
                            reps.push(0);
                        }
                        Some(items) if items.is_empty() => {
                            defs.push(1);
                            reps.push(0);
                        }
                        Some(items) => {
                            for (at, item) in items.iter().enumerate() {
                                values.push(ByteArray::from(item.as_bytes().to_vec()));
                                defs.push(3);
                                reps.push(i16::from(at > 0));
                            }
                        }
                    }
                }
                column
                    .typed::<ByteArrayType>()
                    .write_batch(&values, Some(&defs), Some(&reps))?;
            }
            Kind::Text | Kind::Digest => {
                let (mut values, mut defs) = (Vec::new(), Vec::new());
                for cell in cells {
                    let bytes = match cell {
                        Cell::Text(text) => text.as_ref().map(|text| text.as_bytes().to_vec()),
                        Cell::Bytes(bytes) => bytes.clone(),
                        Cell::Int(_) | Cell::Texts(_) => return Err("not text or bytes".into()),
                    };
                    defs.push(i16::from(bytes.is_some()));
                    values.extend(bytes.map(ByteArray::from));
                }
                column
                    .typed::<ByteArrayType>()
                    .write_batch(&values, Some(&defs), None)?;
            }
        }
        column.close()?;
    }
    group.close()?;
    Ok(writer.into_inner()?)
}

/// A versioned bucket held in memory: each key's current object, and every version by key and id.
#[derive(Debug, Clone, Default)]
pub(crate) struct Bucket {
    pub(crate) current: BTreeMap<String, Vec<u8>>,
    pub(crate) versions: BTreeMap<(String, String), Vec<u8>>,
}

/// No object under that key.
#[derive(Debug)]
pub(crate) struct NoObject;

impl fmt::Display for NoObject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("no such object")
    }
}

impl std::error::Error for NoObject {}

impl Objects for Bucket {
    type Error = NoObject;

    fn get(
        &mut self,
        key: &str,
        version: Option<&str>,
        limit: u64,
    ) -> std::result::Result<Vec<u8>, NoObject> {
        let bytes = match version {
            Some(version) => self.versions.get(&(key.to_owned(), version.to_owned())),
            None => self.current.get(key),
        }
        .ok_or(NoObject)?;
        if u64::try_from(bytes.len()).unwrap() > limit {
            return Err(NoObject);
        }
        Ok(bytes.clone())
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Publishes batches `first` to `last` into `bucket` and records the release in the store, as
/// `markets-archive` does before it moves B (which the caller does): each file's object as its
/// version `v1`, and the release recorded two days ago (past an overlap period of a day) with a
/// catalog backup.
pub(crate) fn publish(admin: &mut Client, bucket: &mut Bucket, (first, last): (i64, i64)) -> Result {
    let id = format!("{first:012}-{last:012}");
    let mut files = Vec::new();
    for (table, columns) in tables() {
        let names: Vec<&str> = columns.iter().map(|(name, _)| *name).collect();
        assert_eq!(fixture_columns(table)?, names, "the columns of {table}");
        let list: Vec<String> = columns.iter().map(|(name, kind)| select(name, *kind)).collect();
        let rows = admin.query(
            &format!(
                "SELECT floor(extract(epoch FROM chunk_time) / 86400)::bigint, {} FROM market.{table}
                  WHERE batch_id BETWEEN $1 AND $2
                  ORDER BY 1, file_version_id, line",
                list.join(", ")
            ),
            &[&first, &last],
        )?;
        let mut days: BTreeMap<i64, Vec<Vec<Cell>>> = BTreeMap::new();
        for row in &rows {
            let cells = columns
                .iter()
                .enumerate()
                .map(|(index, (_, kind))| {
                    let at = index + 1;
                    Ok(match kind {
                        Kind::Int | Kind::Time => Cell::Int(row.try_get(at)?),
                        Kind::Text => Cell::Text(row.try_get(at)?),
                        Kind::Flags => Cell::Texts(row.try_get(at)?),
                        Kind::Digest => Cell::Bytes(row.try_get(at)?),
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            days.entry(row.try_get(0)?).or_default().push(cells);
        }
        for (day, cells) in days {
            let bytes = parquet(&columns, &cells)?;
            let key = format!("archive/data/{table}/{day}/{id}.parquet");
            // The quotes' distribution times of a late-events file.
            let stream = names.iter().position(|name| *name == "stream");
            let distributed = names.iter().position(|name| *name == "distributed_ns").unwrap();
            let quotes: Vec<i64> = cells
                .iter()
                .filter(|row| {
                    stream.is_some_and(|at| matches!(&row[at], Cell::Text(Some(stream)) if stream == "quote"))
                })
                .filter_map(|row| match &row[distributed] {
                    Cell::Int(at) => *at,
                    Cell::Text(_) | Cell::Texts(_) | Cell::Bytes(_) => None,
                })
                .collect();
            let bounds = (quotes.iter().min().copied(), quotes.iter().max().copied());
            files.push((
                table,
                day,
                key.clone(),
                cells.len(),
                bytes.len(),
                hex(&Sha256::digest(&bytes)),
                bounds,
            ));
            bucket
                .versions
                .insert((key.clone(), "v1".to_owned()), bytes.clone());
            bucket.current.insert(key, bytes);
        }
    }
    let mut tx = admin.transaction()?;
    tx.execute(
        "INSERT INTO ingestion.releases (last_batch, first_batch, release_id, recorded_ns)
         VALUES ($1, $2, $3, (extract(epoch FROM now()) * 1e9)::bigint - 2 * 86400000000000)",
        &[&last, &first, &id],
    )?;
    tx.execute(
        "INSERT INTO ingestion.catalog_backups (last_batch, manifest_key, manifest_sha256)
         VALUES ($1, 'archive/catalog/' || $2 || '/manifest.json', repeat('0', 64))",
        &[&last, &id],
    )?;
    for (table, day, key, rows, bytes, sha256, (low, high)) in files {
        tx.execute(
            // Each file's version kept under Object Lock retention for 30 days, as
            // `markets-archive` records it with `archive.retain_days` set.
            "INSERT INTO ingestion.release_files
                 (last_batch, table_name, day, object_key, rows, bytes, sha256, quotes_first_ns, quotes_last_ns,
                  version_id, lock_mode, retained_until_ns)
             VALUES ($1, $2, $3::bigint::integer, $4, $5, $6, $7, $8, $9,
                     'v1', 'GOVERNANCE', (extract(epoch FROM now()) * 1e9)::bigint + 30 * 86400000000000)",
            &[
                &last,
                &table,
                &day,
                &key,
                &i64::try_from(rows)?,
                &i64::try_from(bytes)?,
                &sha256,
                &low,
                &high,
            ],
        )?;
    }
    tx.commit()?;
    Ok(())
}
