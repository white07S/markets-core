//! One release file read: its bytes checked against the manifest, then its Parquet rows read by
//! column name into the store's layout.

use std::collections::BTreeMap;

use bytes::Bytes;
use market_core::BatchId;
use market_store::release::{Archived, Value};
use parquet::file::reader::{FileReader, SerializedFileReader};
use parquet::record::Field;
use sha2::{Digest, Sha256};

/// Why a file's bytes were not read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Unread {
    /// Not the length the manifest records.
    Length(u64),
    /// Not the SHA-256 the manifest records.
    Digest,
    /// Not Parquet as the publisher writes it: what was wrong.
    Format(String),
}

/// Checks `bytes` are the object the manifest records.
pub(crate) fn check(bytes: &[u8], length: u64, sha256: &[u8; 32]) -> Result<(), Unread> {
    let found = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if found != length {
        return Err(Unread::Length(found));
    }
    if Sha256::digest(bytes).as_slice() != sha256.as_slice() {
        return Err(Unread::Digest);
    }
    Ok(())
}

/// A row of a file: the values of the columns asked for, in that order, its batch, and its
/// `stream` (late events only).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileRow {
    pub(crate) archived: Archived,
    pub(crate) stream: Option<String>,
}

fn format(what: impl Into<String>) -> Unread {
    Unread::Format(what.into())
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "every other Parquet type is one the publisher never writes, and is refused"
)]
fn value(name: &str, field: &Field) -> Result<Value, Unread> {
    match field {
        Field::Null => Ok(Value::Null),
        Field::Long(value) => Ok(Value::Int(*value)),
        Field::Int(value) => Ok(Value::Int(i64::from(*value))),
        Field::Str(value) => Ok(Value::Text(value.clone())),
        Field::Bytes(value) => Ok(Value::Bytes(value.data().to_vec())),
        Field::ListInternal(list) => list
            .elements()
            .iter()
            .map(|element| {
                let Field::Str(value) = element else {
                    return Err(format(format!(
                        "{name}: a list element of another type than text"
                    )));
                };
                Ok(value.clone())
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Texts),
        _ => Err(format(format!(
            "{name}: a value of a type the store does not write"
        ))),
    }
}

/// Every row of the Parquet file `bytes` that `keep` keeps, with the values of `columns` in that
/// order. `keep` sees each row's values, its batch and its stream before the row is kept.
pub(crate) fn rows(
    bytes: Vec<u8>,
    columns: &[&str],
    keep: impl Fn(&[Value], BatchId, Option<&str>) -> bool,
) -> Result<Vec<FileRow>, Unread> {
    let reader = SerializedFileReader::new(Bytes::from(bytes)).map_err(|error| format(error.to_string()))?;
    let schema = reader.metadata().file_metadata().schema_descr();
    let names: Vec<String> = schema
        .root_schema()
        .get_fields()
        .iter()
        .map(|field| field.name().to_owned())
        .collect();
    let position: BTreeMap<&str, usize> = names
        .iter()
        .enumerate()
        .map(|(index, name)| (name.as_str(), index))
        .collect();
    let find = |name: &str| {
        position
            .get(name)
            .copied()
            .ok_or_else(|| format(format!("no column {name}")))
    };
    let wanted = columns
        .iter()
        .map(|name| find(name))
        .collect::<Result<Vec<_>, _>>()?;
    let batch_at = find("batch_id")?;
    let stream_at = position.get("stream").copied();
    let mut kept = Vec::new();
    for row in reader
        .get_row_iter(None)
        .map_err(|error| format(error.to_string()))?
    {
        let row = row.map_err(|error| format(error.to_string()))?;
        let fields: Vec<&Field> = row.get_column_iter().map(|(_, field)| field).collect();
        let field = |at: usize| {
            fields
                .get(at)
                .copied()
                .ok_or_else(|| format("a row shorter than its schema"))
        };
        let Field::Long(batch) = field(batch_at)? else {
            return Err(format("batch_id: not an integer"));
        };
        let batch = BatchId::new(*batch).map_err(|_| format("batch_id out of range"))?;
        let stream = match stream_at.map(field).transpose()? {
            Some(Field::Str(stream)) => Some(stream.as_str()),
            None => None,
            Some(_) => return Err(format("stream: not text")),
        };
        let values = wanted
            .iter()
            .zip(columns)
            .map(|(&at, name)| value(name, field(at)?))
            .collect::<Result<Vec<_>, _>>()?;
        if keep(&values, batch, stream) {
            let stream = stream.map(str::to_owned);
            kept.push(FileRow {
                archived: Archived { values, batch },
                stream,
            });
        }
    }
    Ok(kept)
}

#[cfg(test)]
mod tests {
    use market_store::release::{QUOTE_COLUMNS, TRADE_COLUMNS};
    use sha2::{Digest, Sha256};

    use super::*;

    const T0: i64 = 1_767_607_200_000_000_000;
    const S: i64 = 1_000_000_000;

    fn text(value: &str) -> Value {
        Value::Text(value.to_owned())
    }

    /// The first trade of the fixtures (python/tests/test_lake_fixtures.py), in TRADE_COLUMNS.
    fn first_trade() -> Vec<Value> {
        vec![
            Value::Int(11),
            Value::Int(1),
            Value::Int(7),
            Value::Int(T0 + 3600 * S),
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Int(T0 + 11 * S),
            Value::Int(T0 + 10 * S),
            text("ZXAA"),
            text("new"),
            text("T1"),
            Value::Texts(Vec::new()),
            text("10.5"),
            text("EUR"),
            text("monetary"),
            Value::Null,
            text("100"),
            Value::Null,
            Value::Null,
            Value::Bytes(vec![1, 2]),
            text("row;1"),
        ]
    }

    /// The quote of the fixtures, in QUOTE_COLUMNS.
    fn the_quote() -> Vec<Value> {
        vec![
            Value::Int(13),
            Value::Int(1),
            Value::Int(8),
            text("42"),
            Value::Null,
            Value::Null,
            Value::Int(T0 + 5 * S),
            text("9.9"),
            text("book"),
            Value::Null,
            text("10"),
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
        ]
    }

    fn batch(id: i64) -> BatchId {
        BatchId::new(id).unwrap()
    }

    #[test]
    fn trade_reports_written_by_duckdb_are_read_by_column_name() {
        let bytes = include_bytes!("../tests/fixtures/trade_reports.parquet").to_vec();
        let rows = rows(bytes, &TRADE_COLUMNS, |_, _, _| true).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].archived.values, first_trade());
        assert_eq!(
            (rows[0].archived.batch, rows[0].stream.as_deref()),
            (batch(1), None)
        );
        let second = &rows[1].archived.values;
        assert_eq!(second[4], text("18446744073709551615"));
        assert_eq!(
            (second[5].clone(), second[6].clone()),
            (text("isin"), text("QZ4417020139"))
        );
        assert_eq!(
            second[13],
            Value::Texts(vec!["CANC".to_owned(), "AMND".to_owned()])
        );
        assert_eq!(
            (second[14].clone(), second[17].clone()),
            (Value::Null, text("not_available"))
        );
        assert_eq!(second[21], Value::Null);
        assert_eq!(rows[1].archived.batch, batch(2));
    }

    #[test]
    fn late_events_are_told_apart_by_stream() {
        let bytes = include_bytes!("../tests/fixtures/late_events.parquet").to_vec();
        let trades = rows(bytes.clone(), &TRADE_COLUMNS, |_, _, stream| {
            stream == Some("trade")
        })
        .unwrap();
        assert_eq!(trades.len(), 1);
        assert_eq!(trades[0].archived.values, first_trade());
        let quotes = rows(bytes, &QUOTE_COLUMNS, |_, _, stream| stream == Some("quote")).unwrap();
        assert_eq!(quotes.len(), 1);
        assert_eq!(quotes[0].archived.values, the_quote());
        assert_eq!(quotes[0].archived.batch, batch(3));
    }

    #[test]
    fn quote_events_are_read_and_filtered_before_they_are_kept() {
        let bytes = include_bytes!("../tests/fixtures/quote_events.parquet").to_vec();
        let all = rows(bytes.clone(), &QUOTE_COLUMNS, |_, _, _| true).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].archived.values, the_quote());
        let none = rows(bytes, &QUOTE_COLUMNS, |_, batch_id, _| batch_id > batch(3)).unwrap();
        assert!(none.is_empty());
    }

    #[test]
    fn a_column_the_store_does_not_have_is_refused() {
        let bytes = include_bytes!("../tests/fixtures/quote_events.parquet").to_vec();
        assert!(matches!(
            rows(bytes, &["no_such_column"], |_, _, _| true),
            Err(Unread::Format(what)) if what.contains("no_such_column")
        ));
        assert!(matches!(
            rows(b"not parquet".to_vec(), &QUOTE_COLUMNS, |_, _, _| true),
            Err(Unread::Format(_))
        ));
    }

    #[test]
    fn an_object_is_checked_against_its_length_and_digest() {
        let bytes = b"release file".to_vec();
        let digest: [u8; 32] = Sha256::digest(&bytes).into();
        assert_eq!(check(&bytes, 12, &digest), Ok(()));
        assert_eq!(check(&bytes, 13, &digest), Err(Unread::Length(12)));
        let mut other = digest;
        other[0] ^= 1;
        assert_eq!(check(&bytes, 12, &other), Err(Unread::Digest));
    }
}
