use std::collections::HashSet;
use std::io::{self, IsTerminal, Write};

use serde::Serialize;
use serde_json::Value;

use crate::cli::{Globals, OutputFormat};
use crate::error::{AwlError, Result};

#[derive(Debug, Clone)]
pub enum Output {
    One(Value),
    Many(Vec<Value>),
    Plain(String),
}

impl Output {
    pub fn one<T: Serialize>(value: T) -> Result<Self> {
        Ok(Self::One(serde_json::to_value(value)?))
    }

    pub fn many<T: Serialize>(values: Vec<T>) -> Result<Self> {
        let mut out = Vec::with_capacity(values.len());
        for value in values {
            out.push(serde_json::to_value(value)?);
        }
        Ok(Self::Many(out))
    }
}

/// Write command results. Always printed, even with `--quiet`.
pub fn emit(globals: &Globals, output: Output) -> Result<()> {
    let selected = select_field(globals, output)?;
    let mut stdout = io::stdout().lock();
    emit_to(&mut stdout, globals.output, selected).map_err(map_stdout_error)?;
    stdout.flush().map_err(AwlError::stdout_io)?;
    Ok(())
}

/// Write the acknowledgement of a mutation. Suppressed by `--quiet`.
pub fn ack(globals: &Globals, output: Output) -> Result<()> {
    if globals.quiet {
        return Ok(());
    }
    emit(globals, output)
}

/// Stream multi-record output across pages or follow batches without emitting
/// invalid concatenated JSON arrays or repeated table headers.
pub struct StreamEmitter<'a> {
    globals: &'a Globals,
    format: OutputFormat,
    suppress: bool,
    emitted_count: usize,
    headers: Vec<String>,
    widths: Vec<usize>,
    single_for_field: Option<Value>,
}

impl<'a> StreamEmitter<'a> {
    pub fn new(globals: &'a Globals) -> Self {
        Self::new_inner(globals, false)
    }

    pub fn new_ack(globals: &'a Globals) -> Self {
        Self::new_inner(globals, globals.quiet)
    }

    fn new_inner(globals: &'a Globals, suppress: bool) -> Self {
        Self {
            globals,
            format: globals.output.unwrap_or_else(auto_format),
            suppress,
            emitted_count: 0,
            headers: Vec::new(),
            widths: Vec::new(),
            single_for_field: None,
        }
    }

    pub fn push_many<T: Serialize>(&mut self, values: Vec<T>) -> Result<()> {
        let mut out = Vec::with_capacity(values.len());
        for value in values {
            out.push(serde_json::to_value(value)?);
        }
        self.push_batch(out)
    }

    pub fn push_batch(&mut self, values: Vec<Value>) -> Result<()> {
        if self.suppress || values.is_empty() {
            return Ok(());
        }
        let mut stdout = io::stdout().lock();
        self.push_batch_to(&mut stdout, values)
            .map_err(map_stdout_error)?;
        stdout.flush().map_err(AwlError::stdout_io)?;
        Ok(())
    }

    pub fn finish(mut self) -> Result<()> {
        if self.suppress {
            return Ok(());
        }
        let mut stdout = io::stdout().lock();
        self.finish_to(&mut stdout).map_err(map_stdout_error)?;
        stdout.flush().map_err(AwlError::stdout_io)?;
        Ok(())
    }

    fn push_batch_to(&mut self, out: &mut impl Write, values: Vec<Value>) -> Result<()> {
        if self.globals.field.is_some() {
            for value in values {
                self.emitted_count += 1;
                if self.emitted_count > 1 {
                    return Err(AwlError::Usage {
                        message: "--field cannot select from multiple output records".to_owned(),
                    });
                }
                self.single_for_field = Some(value);
            }
            return Ok(());
        }

        match self.format {
            OutputFormat::Json => {
                for value in values {
                    if self.emitted_count == 0 {
                        writeln!(out, "[")?;
                    } else {
                        writeln!(out, ",")?;
                    }
                    let rendered = serde_json::to_string_pretty(&value)?;
                    for (idx, line) in rendered.lines().enumerate() {
                        if idx > 0 {
                            writeln!(out)?;
                        }
                        write!(out, "  {line}")?;
                    }
                    self.emitted_count += 1;
                }
            }
            OutputFormat::Jsonl => {
                for value in values {
                    writeln!(out, "{}", serde_json::to_string(&value)?)?;
                    self.emitted_count += 1;
                }
            }
            OutputFormat::Plain => {
                for value in values {
                    write_plain_line(out, &plain_value(&value))?;
                    self.emitted_count += 1;
                }
            }
            OutputFormat::Yaml => {
                for value in values {
                    write!(out, "{}", serde_yaml::to_string(&[value])?)?;
                    self.emitted_count += 1;
                }
            }
            OutputFormat::Toml => {
                for value in values {
                    let wrapped = serde_json::json!({ "items": [value] });
                    write!(out, "{}", toml::to_string_pretty(&strip_nulls(wrapped))?)?;
                    self.emitted_count += 1;
                }
            }
            OutputFormat::Tsv => {
                if self.headers.is_empty() {
                    self.headers = headers(&values);
                }
                for row in &values {
                    write_tsv_row(out, row, &self.headers)?;
                    self.emitted_count += 1;
                }
            }
            OutputFormat::Table => {
                let first_batch = self.emitted_count == 0;
                if first_batch {
                    self.headers = headers(&values);
                    self.widths = self
                        .headers
                        .iter()
                        .map(|header| header.chars().count())
                        .collect();
                }
                if self.headers.is_empty() {
                    for row in values {
                        writeln!(out, "{}", plain_value(&row))?;
                        self.emitted_count += 1;
                    }
                } else {
                    let rendered = values
                        .iter()
                        .map(|row| {
                            self.headers
                                .iter()
                                .enumerate()
                                .map(|(idx, header)| {
                                    let value =
                                        row.get(header).map(plain_value).unwrap_or_default();
                                    self.widths[idx] = self.widths[idx].max(value.chars().count());
                                    value
                                })
                                .collect::<Vec<_>>()
                        })
                        .collect::<Vec<_>>();
                    if first_batch {
                        write_padded_row(out, &self.headers, &self.widths)?;
                    }
                    for row in rendered {
                        write_padded_row(out, &row, &self.widths)?;
                        self.emitted_count += 1;
                    }
                }
            }
        }
        Ok(())
    }

    fn finish_to(&mut self, out: &mut impl Write) -> Result<()> {
        if self.globals.field.is_some() {
            let Some(value) = self.single_for_field.take() else {
                return Err(AwlError::Usage {
                    message: "--field cannot select from empty output".to_owned(),
                });
            };
            let selected = select_field(self.globals, Output::One(value))?;
            return emit_to(out, self.globals.output, selected);
        }

        match self.format {
            OutputFormat::Json => {
                if self.emitted_count == 0 {
                    writeln!(out, "[]")?;
                } else {
                    writeln!(out, "\n]")?;
                }
            }
            OutputFormat::Yaml if self.emitted_count == 0 => {
                writeln!(out, "[]")?;
            }
            OutputFormat::Toml if self.emitted_count == 0 => {
                writeln!(out, "items = []")?;
            }
            _ => {}
        }
        Ok(())
    }
}

fn emit_to(out: &mut impl Write, format: Option<OutputFormat>, selected: Output) -> Result<()> {
    match (format, selected) {
        // Shell snippets such as `sts assume` must stay raw for `eval "$(...)"`
        // unless a structured format was explicitly requested.
        (None, Output::Plain(value)) => writeln!(out, "{value}")?,
        (format, selected) => match format.unwrap_or_else(auto_format) {
            OutputFormat::Table => write_table(out, selected)?,
            OutputFormat::Json => write_json(out, selected)?,
            OutputFormat::Jsonl => write_jsonl(out, selected)?,
            OutputFormat::Toml => write_toml(out, selected)?,
            OutputFormat::Yaml => write_yaml(out, selected)?,
            OutputFormat::Tsv => write_tsv(out, selected)?,
            OutputFormat::Plain => write_plain(out, selected)?,
        },
    }
    Ok(())
}

fn map_stdout_error(error: AwlError) -> AwlError {
    match error {
        AwlError::Io(io_error) => AwlError::stdout_io(io_error),
        other => other,
    }
}

fn auto_format() -> OutputFormat {
    if io::stdout().is_terminal() {
        OutputFormat::Table
    } else {
        OutputFormat::Jsonl
    }
}

fn select_field(globals: &Globals, output: Output) -> Result<Output> {
    let Some(field) = &globals.field else {
        return Ok(output);
    };

    match output {
        Output::One(Value::Object(mut map)) => {
            let Some(value) = map.remove(field) else {
                return Err(AwlError::Usage {
                    message: format!("field {field:?} does not exist"),
                });
            };
            Ok(Output::One(value))
        }
        Output::One(_) => Err(AwlError::Usage {
            message: "--field requires an object output".to_owned(),
        }),
        Output::Many(mut values) if values.len() == 1 => {
            select_field(globals, Output::One(values.remove(0)))
        }
        Output::Many(values) if values.is_empty() => Err(AwlError::Usage {
            message: "--field cannot select from empty output".to_owned(),
        }),
        Output::Many(_) => Err(AwlError::Usage {
            message: "--field cannot select from multiple output records".to_owned(),
        }),
        Output::Plain(_) => Err(AwlError::Usage {
            message: "--field requires structured output".to_owned(),
        }),
    }
}

fn write_json(out: &mut impl Write, output: Output) -> Result<()> {
    match output {
        Output::One(value) => writeln!(out, "{}", serde_json::to_string_pretty(&value)?)?,
        Output::Many(values) => writeln!(out, "{}", serde_json::to_string_pretty(&values)?)?,
        Output::Plain(value) => writeln!(out, "{}", serde_json::to_string(&value)?)?,
    }
    Ok(())
}

fn write_jsonl(out: &mut impl Write, output: Output) -> Result<()> {
    match output {
        Output::One(value) => writeln!(out, "{}", serde_json::to_string(&value)?)?,
        Output::Many(values) => {
            for value in values {
                writeln!(out, "{}", serde_json::to_string(&value)?)?;
            }
        }
        Output::Plain(value) => writeln!(out, "{}", serde_json::to_string(&value)?)?,
    }
    Ok(())
}

/// TOML has no null and no top-level arrays or scalars: drop nulls, wrap lists
/// as `[[items]]`, and print scalars as plain values.
fn write_toml(out: &mut impl Write, output: Output) -> Result<()> {
    let value = match output {
        Output::One(value @ Value::Object(_)) => value,
        Output::One(value) => return write_plain(out, Output::One(value)),
        Output::Many(values) => serde_json::json!({ "items": values }),
        Output::Plain(value) => {
            write_plain_line(out, &value)?;
            return Ok(());
        }
    };
    write!(out, "{}", toml::to_string_pretty(&strip_nulls(value))?)?;
    Ok(())
}

fn strip_nulls(value: Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .filter(|(_, value)| !value.is_null())
                .map(|(key, value)| (key, strip_nulls(value)))
                .collect(),
        ),
        Value::Array(values) => Value::Array(
            values
                .into_iter()
                .filter(|value| !value.is_null())
                .map(strip_nulls)
                .collect(),
        ),
        other => other,
    }
}

fn write_yaml(out: &mut impl Write, output: Output) -> Result<()> {
    match output {
        Output::One(value) => write!(out, "{}", serde_yaml::to_string(&value)?)?,
        Output::Many(values) => write!(out, "{}", serde_yaml::to_string(&values)?)?,
        Output::Plain(value) => write!(out, "{}", serde_yaml::to_string(&value)?)?,
    }
    Ok(())
}

fn write_plain(out: &mut impl Write, output: Output) -> Result<()> {
    match output {
        Output::Plain(value) => write_plain_line(out, &value)?,
        Output::One(value) => write_plain_line(out, &plain_value(&value))?,
        Output::Many(values) => {
            for value in values {
                write_plain_line(out, &plain_value(&value))?;
            }
        }
    }
    Ok(())
}

/// Avoid doubling a trailing newline when printing multi-line plain values
/// (for example `awl kms decrypt ... --output plain --field plaintext > .env`).
fn write_plain_line(out: &mut impl Write, value: &str) -> Result<()> {
    if value.ends_with('\n') {
        write!(out, "{value}")?;
    } else {
        writeln!(out, "{value}")?;
    }
    Ok(())
}

fn write_tsv(out: &mut impl Write, output: Output) -> Result<()> {
    let rows = match output {
        Output::Plain(value) => {
            writeln!(out, "{}", escape_tsv_cell(&value))?;
            return Ok(());
        }
        Output::One(value) => vec![value],
        Output::Many(values) => values,
    };
    let headers = headers(&rows);
    for row in &rows {
        write_tsv_row(out, row, &headers)?;
    }
    Ok(())
}

fn write_tsv_row(out: &mut impl Write, row: &Value, headers: &[String]) -> Result<()> {
    if headers.is_empty() {
        writeln!(out, "{}", escape_tsv_cell(&plain_value(row)))?;
    } else {
        let cells = headers
            .iter()
            .map(|header| {
                row.get(header)
                    .map(|value| escape_tsv_cell(&plain_value(value)))
                    .unwrap_or_default()
            })
            .collect::<Vec<_>>();
        writeln!(out, "{}", cells.join("\t"))?;
    }
    Ok(())
}

fn escape_tsv_cell(value: &str) -> String {
    if !value.contains(['\t', '\n', '\r']) {
        return value.to_owned();
    }
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            other => out.push(other),
        }
    }
    out
}

fn write_table(out: &mut impl Write, output: Output) -> Result<()> {
    let rows = match output {
        Output::Plain(value) => {
            writeln!(out, "{value}")?;
            return Ok(());
        }
        Output::One(value) => vec![value],
        Output::Many(values) => values,
    };

    let headers = headers(&rows);
    if headers.is_empty() {
        for row in rows {
            writeln!(out, "{}", plain_value(&row))?;
        }
        return Ok(());
    }

    let mut widths = headers
        .iter()
        .map(|header| header.chars().count())
        .collect::<Vec<_>>();
    let rendered = rows
        .iter()
        .map(|row| {
            headers
                .iter()
                .enumerate()
                .map(|(idx, header)| {
                    let value = row.get(header).map(plain_value).unwrap_or_default();
                    widths[idx] = widths[idx].max(value.chars().count());
                    value
                })
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();

    write_padded_row(out, &headers, &widths)?;
    for row in rendered {
        write_padded_row(out, &row, &widths)?;
    }
    Ok(())
}

/// Column order is the first-seen key order across rows.
fn headers(rows: &[Value]) -> Vec<String> {
    let mut headers = Vec::<String>::new();
    let mut seen = HashSet::<&str>::new();
    for row in rows {
        if let Value::Object(map) = row {
            for key in map.keys() {
                if seen.insert(key.as_str()) {
                    headers.push(key.clone());
                }
            }
        }
    }
    headers
}

fn write_padded_row(out: &mut impl Write, row: &[String], widths: &[usize]) -> Result<()> {
    let last = row.len().saturating_sub(1);
    for (idx, cell) in row.iter().enumerate() {
        if idx > 0 {
            write!(out, "  ")?;
        }
        if idx == last {
            write!(out, "{cell}")?;
        } else {
            write!(out, "{cell:width$}", width = widths[idx])?;
        }
    }
    writeln!(out)?;
    Ok(())
}

fn plain_value(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Bool(value) => value.to_string(),
        Value::Number(value) => value.to_string(),
        Value::String(value) => value.clone(),
        Value::Array(_) | Value::Object(_) => serde_json::to_string(value).unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::cli::{Globals, OutputFormat};

    fn test_globals(output: Option<OutputFormat>) -> Globals {
        Globals {
            profile: None,
            region: None,
            endpoint_url: None,
            output,
            field: None,
            quiet: false,
            verbose: 0,
            role_arn: None,
            role_session_name: None,
            mfa_serial: None,
            mfa_token: None,
            retry_mode: None,
            max_attempts: None,
        }
    }

    #[test]
    fn toml_wraps_lists_and_drops_nulls() {
        let mut out = Vec::new();
        crate::output::write_toml(
            &mut out,
            crate::output::Output::Many(vec![json!({ "name": "a", "missing": null })]),
        )
        .expect("toml renders");
        let text = String::from_utf8(out).expect("utf-8");
        assert!(text.contains("[[items]]"), "{text}");
        assert!(text.contains("name = \"a\""), "{text}");
        assert!(!text.contains("missing"), "{text}");
    }

    #[test]
    fn table_keeps_field_order() {
        let mut out = Vec::new();
        crate::output::write_table(
            &mut out,
            crate::output::Output::One(json!({ "zeta": 1, "alpha": 2 })),
        )
        .expect("table renders");
        let text = String::from_utf8(out).expect("utf-8");
        assert!(text.starts_with("zeta  alpha"), "{text}");
    }

    #[test]
    fn tsv_escapes_tabs_and_newlines() {
        let mut out = Vec::new();
        crate::output::write_tsv(
            &mut out,
            crate::output::Output::One(json!({ "id": "1", "msg": "a\tb\nc\rd" })),
        )
        .expect("tsv renders");
        let text = String::from_utf8(out).expect("utf-8");
        assert_eq!(text, "1\ta\\tb\\nc\\rd\n");
    }

    #[test]
    fn plain_does_not_double_trailing_newline() {
        let mut out = Vec::new();
        crate::output::write_plain(
            &mut out,
            crate::output::Output::One(json!("FOO=1\nBAR=2\n")),
        )
        .expect("plain renders");
        assert_eq!(String::from_utf8(out).expect("utf-8"), "FOO=1\nBAR=2\n");
    }

    #[test]
    fn stream_emitter_produces_valid_json_across_batches() {
        let globals = test_globals(Some(OutputFormat::Json));
        let mut emitter = crate::output::StreamEmitter::new(&globals);
        let mut out = Vec::new();
        emitter
            .push_batch_to(&mut out, vec![json!({ "id": 1 })])
            .expect("first batch");
        emitter
            .push_batch_to(&mut out, vec![json!({ "id": 2 }), json!({ "id": 3 })])
            .expect("second batch");
        emitter.finish_to(&mut out).expect("finish");
        let parsed: serde_json::Value =
            serde_json::from_slice(&out).expect("streamed json is valid");
        assert_eq!(parsed, json!([{ "id": 1 }, { "id": 2 }, { "id": 3 }]));
    }

    #[test]
    fn stream_emitter_prints_table_header_once() {
        let globals = test_globals(Some(OutputFormat::Table));
        let mut emitter = crate::output::StreamEmitter::new(&globals);
        let mut out = Vec::new();
        emitter
            .push_batch_to(&mut out, vec![json!({ "id": "1", "msg": "hi" })])
            .expect("first batch");
        emitter
            .push_batch_to(&mut out, vec![json!({ "id": "2", "msg": "bye" })])
            .expect("second batch");
        emitter.finish_to(&mut out).expect("finish");
        let text = String::from_utf8(out).expect("utf-8");
        assert_eq!(text.matches("id  msg").count(), 1, "{text}");
        assert_eq!(text.lines().count(), 3, "{text}");
    }
}
