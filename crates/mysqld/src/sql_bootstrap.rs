// Copyright (c) 2010, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_bootstrap.cc.

//! Takes a script apart into statements, without knowing SQL: quotes, comments, `DELIMITER $$`.

use std::io::BufRead;

/// `MAX_BOOTSTRAP_QUERY_SIZE`, `MAX_BOOTSTRAP_LINE_SIZE`; each with a zero at the end.
const MAX_BOOTSTRAP_QUERY_SIZE: usize = 74000;
const MAX_BOOTSTRAP_LINE_SIZE: usize = 74000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum CodeState {
    Normal,
    InSingleQuote,
    InDoubleQuote,
    InDashDashComment,
    InSlashStarComment,
    InPoundComment,
}
use CodeState::*;

#[derive(Clone, Copy, Default)]
struct Position {
    line: usize,
    column: usize,
}

/// `bootstrap_error` with `report_error_details`: the text of the error. `None` is the end of the file.
pub type NextQuery = Result<Option<Vec<u8>>, String>;

/// `bootstrap_parser_state` and the file it reads.
pub struct BootstrapParser<R> {
    input: R,
    filename: String,
    /// The rest of a line behind the end of a statement.
    unget: Vec<u8>,
    dollars: bool,
    code_state: CodeState,
    current_line: usize,
    last_open_quote: Position,
    last_open_comment: Position,
    last_query_start: Position,
}

fn is_space(c: u8) -> bool {
    c.is_ascii_whitespace() || c == 0x0B
}

impl<R: BufRead> BootstrapParser<R> {
    pub fn new(filename: &str, input: R) -> Self {
        BootstrapParser {
            input,
            filename: filename.into(),
            unget: Vec::new(),
            dollars: false,
            code_state: Normal,
            current_line: 0,
            last_open_quote: Position::default(),
            last_open_comment: Position::default(),
            last_query_start: Position::default(),
        }
    }

    /// `fgets`: a line with its end, or as much of it as the buffer takes. What follows a zero byte is lost.
    fn fgets(&mut self) -> std::io::Result<Option<Vec<u8>>> {
        let mut line = Vec::new();
        loop {
            let part = self.input.fill_buf()?;
            let left = MAX_BOOTSTRAP_LINE_SIZE - 1 - line.len();
            if part.is_empty() || left == 0 {
                break;
            }
            let part = &part[..part.len().min(left)];
            let end = part.iter().position(|&c| c == b'\n').map(|i| i + 1);
            let used = end.unwrap_or(part.len());
            line.extend_from_slice(&part[..used]);
            self.input.consume(used);
            if end.is_some() {
                break;
            }
        }
        if line.is_empty() {
            return Ok(None);
        }
        if let Some(end) = line.iter().position(|&c| c == 0) {
            line.truncate(end);
        }
        Ok(Some(line))
    }

    fn at(&self, i: usize) -> Position {
        Position {
            line: self.current_line + 1,
            column: i + 1,
        }
    }

    fn not_terminated(&self, what: &str, since: Position) -> String {
        format!(
            "End of file {} at line {}, while inside a {what} started at {}:{}\n",
            self.filename, self.current_line, since.line, since.column
        )
    }

    /// `read_bootstrap_query`: the next statement with its semicolon, but without `$$`.
    pub fn next_query(&mut self) -> NextQuery {
        let mut query = Vec::new();
        self.last_query_start = Position {
            line: self.current_line,
            column: 1,
        };
        loop {
            let line = if self.unget.is_empty() {
                self.fgets().map_err(|e| {
                    let code = e.raw_os_error().unwrap_or(0);
                    format!(
                        "Input Output error while reading file {}, line {}, I/O error code {code}\n",
                        self.filename, self.current_line
                    )
                })?
            } else {
                Some(std::mem::take(&mut self.unget))
            };
            let Some(line) = line else {
                if query.is_empty() {
                    return Ok(None);
                }
                return match self.code_state {
                    InSingleQuote => Err(self.not_terminated("single quote string", self.last_open_quote)),
                    InDoubleQuote => Err(self.not_terminated("double quote string", self.last_open_quote)),
                    InSlashStarComment => Err(self.not_terminated("comment", self.last_open_comment)),
                    _ => Ok(Some(query)),
                };
            };
            if self.code_state == Normal {
                let lead = line.iter().take_while(|&&c| is_space(c)).count();
                if lead == line.len() {
                    // An empty line is not counted.
                    continue;
                }
                let text = &line[lead..];
                let begins = |word: &[u8]| text.len() >= word.len() && text[..word.len()].eq_ignore_ascii_case(word);
                if begins(b"DELIMITER") {
                    self.current_line += 1;
                    self.dollars = match () {
                        () if begins(b"DELIMITER ;") => false,
                        () if begins(b"DELIMITER $$") => true,
                        () => {
                            let (file, line) = (&self.filename, self.current_line);
                            return Err(format!("Unsupported DELIMITER, file {file}, line {line}\n"));
                        }
                    };
                    continue;
                }
            }
            // Where the statement ends, and where the next one begins.
            let end = self.scan(&line);
            if matches!(self.code_state, InPoundComment | InDashDashComment) {
                self.code_state = Normal;
            }
            if query.len() + line.len() + 1 >= MAX_BOOTSTRAP_QUERY_SIZE {
                let start = self.last_query_start;
                return Err(format!(
                    "Max query size reached at file {}, line {}, query started at {}:{}\n",
                    self.filename, self.current_line, start.line, start.column
                ));
            }
            self.current_line += 1;
            let Some((end, next)) = end else {
                query.extend_from_slice(&line);
                continue;
            };
            query.extend_from_slice(&line[..end]);
            let rest = &line[next..];
            let rest = &rest[rest.iter().take_while(|&&c| is_space(c)).count()..];
            if !rest.is_empty() {
                self.unget = rest.to_vec();
                self.current_line -= 1;
            }
            return Ok(Some(query));
        }
    }

    fn scan(&mut self, line: &[u8]) -> Option<(usize, usize)> {
        let next = |i: usize| line.get(i + 1).copied().unwrap_or(0);
        let mut i = 0;
        while i < line.len() {
            let c = line[i];
            match self.code_state {
                Normal => match c {
                    b'\'' | b'"' => {
                        self.code_state = if c == b'"' { InDoubleQuote } else { InSingleQuote };
                        self.last_open_quote = self.at(i);
                    }
                    b'#' => {
                        self.code_state = InPoundComment;
                        self.last_open_comment = self.at(i);
                    }
                    b'/' if next(i) == b'*' => {
                        self.code_state = InSlashStarComment;
                        self.last_open_comment = self.at(i);
                        i += 1;
                    }
                    b'-' if next(i) == b'-' && is_space(next(i + 1)) => {
                        self.code_state = InDashDashComment;
                        self.last_open_comment = self.at(i);
                        i += 2;
                    }
                    b';' if !self.dollars => return Some((i + 1, i + 1)),
                    b'$' if self.dollars && next(i) == b'$' => return Some((i, i + 2)),
                    _ => {}
                },
                InSingleQuote | InDoubleQuote => {
                    let quote = if self.code_state == InDoubleQuote { b'"' } else { b'\'' };
                    if c == b'\\' && (next(i) == b'\\' || next(i) == quote) || c == quote && next(i) == quote {
                        i += 1;
                    } else if c == quote {
                        self.code_state = Normal;
                    }
                }
                InSlashStarComment if c == b'*' && next(i) == b'/' => {
                    i += 1;
                    self.code_state = Normal;
                }
                _ => {}
            }
            i += 1;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(script: &str) -> (Vec<String>, Option<String>) {
        let mut parser = BootstrapParser::new("t.sql", script.as_bytes());
        let mut queries = Vec::new();
        loop {
            match parser.next_query() {
                Ok(Some(q)) => queries.push(String::from_utf8(q).unwrap()),
                Ok(None) => return (queries, None),
                Err(e) => return (queries, Some(e)),
            }
        }
    }

    #[test]
    fn scripts_come_apart() {
        // As sql/sql_bootstrap.cc, compiled by itself, takes them apart.
        for (script, queries) in [
            (
                "query 1;\nquery 2;\nquery 3;\nquery 4;",
                &["query 1;", "query 2;", "query 3;", "query 4;"][..],
            ),
            (
                "-- C1\nquery 1;\n# C2\n  \nquery 2;\n",
                &["-- C1\nquery 1;", "# C2\nquery 2;"],
            ),
            ("a; b;\nc\n;", &["a;", "b;", "c\n;"]),
            (
                "select ';', \";\", 'it''s', '\\'' /* ; */;",
                &["select ';', \";\", 'it''s', '\\'' /* ; */;"],
            ),
            ("delimiter $$\na; b $$ c$$\nDELIMITER ;\nd;", &["a; b ", "c", "d;"]),
            ("x --;\ny -- ;\nz;", &["x --;", "y -- ;\nz;"]),
            ("last", &["last"]),
        ] {
            assert_eq!(
                all(script),
                (queries.iter().map(|q| q.to_string()).collect(), None),
                "{script}"
            );
        }
        for (script, error) in [
            (
                "a;\nselect 'abc",
                "End of file t.sql at line 2, while inside a single quote string started at 2:8\n",
            ),
            (
                "/* c\n\n",
                "End of file t.sql at line 2, while inside a comment started at 1:1\n",
            ),
            ("DELIMITER //\n", "Unsupported DELIMITER, file t.sql, line 1\n"),
        ] {
            assert_eq!(all(script).1.as_deref(), Some(error), "{script}");
        }
        let long = "x".repeat(80_000);
        let error = "Max query size reached at file t.sql, line 0, query started at 0:1\n";
        assert_eq!(all(&long).1.as_deref(), Some(error));
    }
}
