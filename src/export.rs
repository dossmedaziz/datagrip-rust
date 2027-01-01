//! Writing rows as CSV, JSON or INSERT statements.

use crate::db::{Column, Error, Result, RowSink, Session, Stored, lite};
use crate::sql::{self, Dialect};
use std::{
    io::{self, BufWriter, Write},
    path::Path,
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Format {
    Csv,
    Json,
    Sql,
}

impl Format {
    pub fn ext(self) -> &'static str {
        match self {
            Format::Csv => "csv",
            Format::Json => "json",
            Format::Sql => "sql",
        }
    }
}

pub struct Writer<W: Write> {
    out: W,
    format: Format,
    dialect: Dialect,
    /// Target of INSERT statements, already quoted.
    table: String,
    cols: Vec<Column>,
    first: bool,
}

/// SQL literal for a displayed value.
pub fn literal(v: Option<&str>, c: &Column, stored: Stored, d: Dialect) -> String {
    match v {
        None => "NULL".into(),
        Some(v) if d == Dialect::Sqlite => lite::literal(v, stored),
        Some(v) if d == Dialect::MySql && c.binary && v.starts_with("0x") => {
            if v.len() == 2 { "''".into() } else { v.into() }
        }
        Some(v) if c.numeric && is_number(v) => v.into(),
        Some(v) => sql::quote_str(v, d),
    }
}

pub fn is_number(v: &str) -> bool {
    v.parse::<f64>().is_ok_and(f64::is_finite) && v.bytes().all(|b| b.is_ascii_digit() || b"+-.eE".contains(&b))
}

fn csv(v: &str) -> String {
    if v.is_empty() || v.contains([',', '"', '\n', '\r']) || v.starts_with(' ') || v.ends_with(' ') {
        format!("\"{}\"", v.replace('"', "\"\""))
    } else {
        v.into()
    }
}

impl<W: Write> Writer<W> {
    pub fn new(out: W, format: Format, dialect: Dialect, table: String) -> Self {
        Self { out, format, dialect, table, cols: vec![], first: true }
    }
    pub fn finish(mut self) -> io::Result<W> {
        if self.format == Format::Json {
            self.out.write_all(if self.first { b"[]\n" } else { b"\n]\n" })?;
        }
        self.out.flush()?;
        Ok(self.out)
    }
}

impl<W: Write> RowSink for Writer<W> {
    fn columns(&mut self, cols: &[Column]) -> io::Result<()> {
        self.cols = cols.to_vec();
        if self.format == Format::Csv {
            let h: Vec<_> = cols.iter().map(|c| csv(&c.name)).collect();
            writeln!(self.out, "{}", h.join(","))?;
        }
        Ok(())
    }

    fn row(&mut self, cells: &[Option<&str>], stored: &[Stored]) -> io::Result<()> {
        let stored = |i: usize| stored.get(i).copied().unwrap_or_default();
        match self.format {
            // NULL is an empty field, an empty string is "".
            Format::Csv => {
                let r: Vec<_> = cells.iter().map(|c| c.map(csv).unwrap_or_default()).collect();
                writeln!(self.out, "{}", r.join(","))?;
            }
            Format::Json => {
                self.out.write_all(if self.first { b"[\n  {" } else { b",\n  {" })?;
                for (i, (c, v)) in self.cols.iter().zip(cells).enumerate() {
                    if i > 0 {
                        self.out.write_all(b", ")?;
                    }
                    serde_json::to_writer(&mut self.out, &c.name)?;
                    self.out.write_all(b": ")?;
                    match v {
                        None => self.out.write_all(b"null")?,
                        // Only text that is already a valid JSON number is written bare.
                        Some(v) if (match stored(i) { Stored::Any => c.numeric, k => matches!(k, Stored::Integer | Stored::Real) }) && serde_json::from_str::<serde_json::Number>(v).is_ok() => {
                            self.out.write_all(v.as_bytes())?
                        }
                        Some("t") if c.type_name == "bool" => self.out.write_all(b"true")?,
                        Some("f") if c.type_name == "bool" => self.out.write_all(b"false")?,
                        Some(v) => serde_json::to_writer(&mut self.out, v)?,
                    }
                }
                self.out.write_all(b"}")?;
            }
            Format::Sql => {
                let names: Vec<_> = self.cols.iter().map(|c| sql::quote_ident(&c.name, self.dialect)).collect();
                let vals: Vec<_> = self.cols.iter().zip(cells).enumerate().map(|(i, (c, v))| literal(*v, c, stored(i), self.dialect)).collect();
                writeln!(self.out, "INSERT INTO {} ({}) VALUES ({});", self.table, names.join(", "), vals.join(", "))?;
            }
        }
        self.first = false;
        Ok(())
    }
}

/// Export a query to `path`. The file appears only once it is complete.
pub async fn to_file(s: &Session, query: &str, path: &Path, format: Format, table: String) -> Result<u64> {
    let io = |e: io::Error| Error::msg(format!("Cannot write {}: {e}", path.display()));
    s.not_itself(path)?;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".part");
    let file = std::fs::File::create(&tmp).map_err(io)?;
    let mut w = Writer::new(BufWriter::with_capacity(1 << 16, file), format, s.dialect(), table);
    let done = match s.stream(query, &mut w).await {
        Ok(n) => w.finish().and_then(|_| std::fs::rename(&tmp, path)).map(|()| n).map_err(io),
        Err(e) => Err(e),
    };
    if done.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    done
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(f: Format) -> String {
        let col = |n: &str, numeric| Column { name: n.into(), numeric, ..Default::default() };
        let mut w = Writer::new(Vec::new(), f, Dialect::Postgres, "\"t\"".into());
        w.columns(&[col("id", true), col("na\"me", false)]).unwrap();
        w.row(&[Some("1"), Some("a,\"b\"\n")], &[]).unwrap();
        w.row(&[None, Some("")], &[]).unwrap();
        String::from_utf8(w.finish().unwrap()).unwrap()
    }

    #[test]
    fn formats() {
        assert_eq!(write(Format::Csv), "id,\"na\"\"me\"\n1,\"a,\"\"b\"\"\n\"\n,\"\"\n");
        let j: serde_json::Value = serde_json::from_str(&write(Format::Json)).unwrap();
        assert_eq!(j[0]["id"], 1);
        assert_eq!(j[0]["na\"me"], "a,\"b\"\n");
        assert!(j[1]["id"].is_null());
        assert!(write(Format::Sql).contains("VALUES (NULL, '');"));
    }
}
