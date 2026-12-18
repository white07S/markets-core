//! A file's text as lines, and a line as fields.
//!
//! Lines are split where Python's `str.splitlines` splits them, so a line number here is the
//! line number the Python parser gives the same row: the header is line 0, the first data line
//! is line 1, and an empty line still takes a number.

/// Splits `text` into lines at every line boundary `str.splitlines` knows: `\n`, `\r\n`, `\r`,
/// vertical tab, form feed, the file, group and record separators (`\x1c` to `\x1e`), NEL
/// (`\u{85}`), and the line and paragraph separators (`\u{2028}`, `\u{2029}`). A final boundary
/// does not start another line.
pub(crate) fn lines(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        match rest.char_indices().find(|&(_, c)| is_line_boundary(c)) {
            Some((at, c)) => {
                out.push(rest.get(..at).unwrap_or_default());
                let after = rest.get(at..).unwrap_or_default();
                let skip = if after.starts_with("\r\n") {
                    2
                } else {
                    c.len_utf8()
                };
                rest = after.get(skip..).unwrap_or_default();
            }
            None => {
                out.push(rest);
                rest = "";
            }
        }
    }
    out
}

const fn is_line_boundary(c: char) -> bool {
    matches!(
        c,
        '\n' | '\r'
            | '\u{0b}'
            | '\u{0c}'
            | '\u{1c}'
            | '\u{1d}'
            | '\u{1e}'
            | '\u{85}'
            | '\u{2028}'
            | '\u{2029}'
    )
}

/// Reads the fields of one line at a time: separated by semicolons, with CSV quoting (a field in
/// double quotes may hold a semicolon, and `""` inside it is one quote), as Python's `csv` module
/// reads them. One reader serves every line of a file; building one per line costs more than
/// reading the line.
pub(crate) struct FieldReader {
    reader: csv_core::Reader,
    output: Vec<u8>,
    ends: Vec<usize>,
}

impl FieldReader {
    pub(crate) fn new() -> Self {
        Self {
            reader: csv_core::ReaderBuilder::new().delimiter(b';').build(),
            output: vec![0; 256],
            ends: vec![0; 32],
        }
    }

    /// The fields of `line`, which holds no line break. An empty line has no fields.
    pub(crate) fn fields(&mut self, line: &str) -> Vec<String> {
        self.reader.reset();
        // The line's first byte goes in alone: `csv_core` drops a byte-order mark at the start of
        // its first input, and Python keeps one at the start of a line as text. The end of the
        // line is the end of the input (an empty slice), so an unclosed quote ends there.
        let bytes = line.as_bytes();
        let (first, rest) = bytes.split_at(bytes.len().min(1));
        let mut parts = [first, rest, &[]]
            .into_iter()
            .filter(|part| !part.is_empty())
            .chain([&[][..]]);
        let mut input = parts.next().unwrap_or_default();
        let (mut written, mut fields) = (0_usize, 0_usize);
        loop {
            let output = self.output.get_mut(written..).unwrap_or_default();
            let ends = self.ends.get_mut(fields..).unwrap_or_default();
            let (result, read, wrote, ended) = self.reader.read_record(input, output, ends);
            input = input.get(read..).unwrap_or_default();
            written = written.saturating_add(wrote);
            fields = fields.saturating_add(ended);
            match result {
                csv_core::ReadRecordResult::InputEmpty => input = parts.next().unwrap_or_default(),
                csv_core::ReadRecordResult::OutputFull => {
                    self.output.resize(self.output.len().saturating_mul(2), 0)
                }
                csv_core::ReadRecordResult::OutputEndsFull => {
                    self.ends.resize(self.ends.len().saturating_mul(2), 0)
                }
                csv_core::ReadRecordResult::Record => break,
                csv_core::ReadRecordResult::End => return Vec::new(),
            }
        }
        let mut start = 0;
        self.ends
            .get(..fields)
            .unwrap_or_default()
            .iter()
            .map(|&end| {
                let field = self.output.get(start..end).unwrap_or_default();
                start = end;
                // Fields are the line's bytes without some ASCII quotes, split at ASCII `;`, so
                // they are UTF-8; nothing is replaced.
                String::from_utf8_lossy(field).into_owned()
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::{FieldReader, lines};

    fn fields(line: &str) -> Vec<String> {
        FieldReader::new().fields(line)
    }

    #[test]
    fn lines_split_like_python() {
        assert_eq!(lines(""), Vec::<&str>::new());
        assert_eq!(lines("a\nb\n"), ["a", "b"]);
        assert_eq!(lines("a\r\nb\rc\u{2028}d\n\ne"), ["a", "b", "c", "d", "", "e"]);
        assert_eq!(lines("\n"), [""]);
        assert_eq!(lines("a\r\r\nb"), ["a", "", "b"]);
    }

    #[test]
    fn fields_follow_csv_quoting() {
        assert_eq!(fields("a;b;;c"), ["a", "b", "", "c"]);
        assert_eq!(fields("a;\"b;c\"\"d\";e"), ["a", "b;c\"d", "e"]);
        assert_eq!(fields("a;b\"c"), ["a", "b\"c"]);
        assert_eq!(fields(""), Vec::<String>::new());
        assert_eq!(fields(" "), [" "]);
        assert_eq!(fields("a;\"b"), ["a", "b"]);
        assert_eq!(fields("\u{feff}x;y"), ["\u{feff}x", "y"]);
        let long = "x".repeat(1000);
        assert_eq!(fields(&format!("{long};{long}")), [long.clone(), long]);
        assert_eq!(fields(&";".repeat(100)).len(), 101);
        // One reader, many lines: no state carries over, an unclosed quote included.
        let mut reader = FieldReader::new();
        assert_eq!(reader.fields("\"open;a"), ["open;a"]);
        assert_eq!(reader.fields("b;c"), ["b", "c"]);
    }
}
