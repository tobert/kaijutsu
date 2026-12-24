//! Prices as CSV: the text `/run/prices` serves and `kj price import` reads.
//!
//! One row is one rate, for one meter:
//!
//! ```csv
//! provider,model,meter,unit,per,rate,from,source
//! deepseek,deepseek-flash,input,usd,1000000,0.27,1764547200000,pricing page
//! anthropic,,tool:web_search,usd,1,0.01,1764547200000,pricing page
//! ```
//!
//! A model's meters are the token kinds `model_prices` has a rate for. A
//! provider-billed tool is the meter `tool:<name>` with an empty model. A rate
//! the store does not know has no row, so a missing row is unknown and a free
//! meter is a row with rate 0.
//!
//! `unit` and `per` are columns so a file states what it means. The store holds
//! micro-dollars per million tokens and per tool call, and the reader refuses
//! any other unit or quantity.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::kernel_db::{ModelPriceRow, ToolPriceRow};

const UNIT: &str = "usd";
const PER_MILLION: u64 = 1_000_000;
const PER_CALL: u64 = 1;
const TOOL_PREFIX: &str = "tool:";

/// The token meters, in the order they are written.
pub(crate) const METERS: [&str; 5] = ["input", "output", "cache_read", "cache_write_5m", "cache_write_1h"];

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    provider: String,
    model: String,
    meter: String,
    unit: String,
    per: u64,
    /// Decimal text, never a float: rates are stored exactly.
    rate: String,
    /// Unix milliseconds; empty is the moment of the import.
    #[serde(default)]
    from: Option<i64>,
    #[serde(default)]
    source: String,
}

/// What a price is for.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Target {
    Model { provider: String, model: String },
    Tool { provider: String, tool: String },
}

impl Target {
    pub(crate) fn provider(&self) -> &str {
        match self {
            Self::Model { provider, .. } | Self::Tool { provider, .. } => provider,
        }
    }
}

impl std::fmt::Display for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Model { provider, model } => write!(f, "{provider}/{model}"),
            Self::Tool { provider, tool } => write!(f, "{provider} tool {tool}"),
        }
    }
}

/// Rates in micro-dollars, in [`METERS`] order for a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Rates {
    Model([Option<i64>; 5]),
    Tool(i64),
}

impl From<&ModelPriceRow> for Rates {
    fn from(p: &ModelPriceRow) -> Self {
        Self::Model([Some(p.input), Some(p.output), p.cache_read, p.cache_write_5m, p.cache_write_1h])
    }
}

impl From<&ToolPriceRow> for Rates {
    fn from(p: &ToolPriceRow) -> Self {
        Self::Tool(p.per_call)
    }
}

/// One target's price as a file gives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    pub(crate) target: Target,
    pub(crate) rates: Rates,
    pub(crate) from: Option<i64>,
    pub(crate) source: String,
}

/// Write prices as CSV, header first, in the order given.
pub(crate) fn render(models: &[ModelPriceRow], tools: &[ToolPriceRow]) -> Result<Vec<u8>, String> {
    let mut out = csv::WriterBuilder::new().has_headers(false).from_writer(Vec::new());
    let failed = |e: csv::Error| format!("prices could not be written as CSV: {e}");
    out.write_record(["provider", "model", "meter", "unit", "per", "rate", "from", "source"]).map_err(failed)?;
    let mut write = |provider: &str, model: &str, meter: String, per: u64, micros: i64, from: i64, source: &str| {
        out.serialize(Row {
            provider: provider.into(),
            model: model.into(),
            meter,
            unit: UNIT.into(),
            per,
            rate: decimal(micros),
            from: Some(from),
            source: source.into(),
        })
        .map_err(failed)
    };
    for p in models {
        let Rates::Model(rates) = Rates::from(p) else { unreachable!("a model price has model rates") };
        for (meter, micros) in METERS.iter().zip(rates) {
            if let Some(micros) = micros {
                write(&p.provider, &p.model, meter.to_string(), PER_MILLION, micros, p.effective_from, &p.source)?;
            }
        }
    }
    for p in tools {
        write(&p.provider, "", format!("{TOOL_PREFIX}{}", p.tool), PER_CALL, p.per_call, p.effective_from, &p.source)?;
    }
    out.into_inner().map_err(|e| format!("prices could not be written as CSV: {e}"))
}

/// Read a price file. A target may have one price in a file, and a model needs
/// its input and output rates; a cache meter with no row is unknown.
pub(crate) fn parse(text: &[u8]) -> Result<Vec<Entry>, String> {
    struct Partial {
        line: u64,
        rates: [Option<i64>; 5],
        from: Option<i64>,
        source: String,
    }
    let mut models: BTreeMap<Target, Partial> = BTreeMap::new();
    let mut entries: BTreeMap<Target, Entry> = BTreeMap::new();
    let mut reader = csv::ReaderBuilder::new().trim(csv::Trim::All).from_reader(text);
    let headers = reader.headers().map_err(|e| e.to_string())?.clone();
    let mut record = csv::StringRecord::new();
    while reader.read_record(&mut record).map_err(|e| e.to_string())? {
        let line = record.position().map_or(0, |p| p.line());
        let at = |what: String| format!("line {line}: {what}");
        let row: Row = record.deserialize(Some(&headers)).map_err(|e| at(e.to_string()))?;
        if row.provider.is_empty() {
            return Err(at("provider is empty".into()));
        }
        if row.unit != UNIT {
            return Err(at(format!("unit '{}' is not supported; the price store holds '{UNIT}' only", row.unit)));
        }
        let micros = super::kj::price::parse_dollars(&row.rate, "dollars, like 3 or 0.30").map_err(&at)?;
        let per = |want: u64| {
            if row.per == want {
                Ok(())
            } else {
                Err(at(format!("per is {}, but '{}' is priced per {want}", row.per, row.meter)))
            }
        };
        if let Some(tool) = row.meter.strip_prefix(TOOL_PREFIX) {
            if tool.is_empty() {
                return Err(at("the meter names no tool: write tool:<name>".into()));
            }
            if !row.model.is_empty() {
                return Err(at("a tool is priced per backend; leave model empty".into()));
            }
            per(PER_CALL)?;
            let target = Target::Tool { provider: row.provider, tool: tool.to_string() };
            if entries.contains_key(&target) {
                return Err(at(format!("{target} is priced twice in this file")));
            }
            let entry = Entry { target: target.clone(), rates: Rates::Tool(micros), from: row.from, source: row.source };
            entries.insert(target, entry);
            continue;
        }
        let Some(slot) = METERS.iter().position(|m| *m == row.meter) else {
            return Err(at(format!("unknown meter '{}'; use one of {}, or tool:<name>", row.meter, METERS.join(", "))));
        };
        if row.model.is_empty() {
            return Err(at(format!("meter '{}' needs a model", row.meter)));
        }
        per(PER_MILLION)?;
        let target = Target::Model { provider: row.provider, model: row.model };
        let name = target.to_string();
        let price = models.entry(target).or_insert_with(|| Partial {
            line,
            rates: [None; 5],
            from: row.from,
            source: row.source.clone(),
        });
        if price.from != row.from || price.source != row.source {
            return Err(at(format!("{name} has one price per file: its rows must share from and source")));
        }
        if price.rates[slot].replace(micros).is_some() {
            return Err(at(format!("{name} has two '{}' rows", row.meter)));
        }
    }
    for (target, price) in models {
        for (slot, meter) in METERS.iter().enumerate().take(2) {
            if price.rates[slot].is_none() {
                return Err(format!("line {}: {target} has no '{meter}' row; a model needs input and output", price.line));
            }
        }
        let entry = Entry { target: target.clone(), rates: Rates::Model(price.rates), from: price.from, source: price.source };
        entries.insert(target, entry);
    }
    if entries.is_empty() {
        return Err("the file has no prices".into());
    }
    Ok(entries.into_values().collect())
}

/// Micro-dollars as an exact decimal, at least two places.
fn decimal(micros: i64) -> String {
    super::kj::price::dollars(micros).trim_start_matches('$').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEADER: &str = "provider,model,meter,unit,per,rate,from,source\n";

    fn model_row(cache_read: Option<i64>) -> ModelPriceRow {
        ModelPriceRow {
            price_id: 1, provider: "deepseek".into(), model: "flash".into(), effective_from: 5,
            input: 270_000, output: 1_100_000, cache_read, cache_write_5m: None, cache_write_1h: Some(0),
            source: "page 2, \"rates\"\nJuly".into(), set_by: None, created_at: 0,
        }
    }

    /// What is written reads back the same: commas, quotes and newlines in the
    /// source, an unknown rate, and a rate of zero.
    #[test]
    fn a_written_price_reads_back_unchanged() {
        let model = model_row(None);
        let tool = ToolPriceRow {
            price_id: 1, provider: "anthropic".into(), tool: "web_search".into(), effective_from: 7,
            per_call: 10_000, source: String::new(), set_by: None, created_at: 0,
        };
        let text = render(std::slice::from_ref(&model), std::slice::from_ref(&tool)).unwrap();
        let shown = String::from_utf8(text.clone()).unwrap();
        assert!(shown.starts_with(HEADER), "{shown}");
        assert!(!shown.contains("cache_read"), "an unknown rate has no row: {shown}");
        assert!(shown.contains("cache_write_1h,usd,1000000,0.00"), "a free meter is a zero row: {shown}");
        let entries = parse(&text).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].rates, Rates::from(&model));
        assert_eq!((entries[0].from, entries[0].source.as_str()), (Some(5), model.source.as_str()));
        assert_eq!((entries[1].rates, entries[1].from), (Rates::Tool(10_000), Some(7)));
    }

    #[test]
    fn a_malformed_file_is_refused_with_its_line() {
        for (body, want) in [
            ("d,m,input,gil,1000000,1,,\n", "unit 'gil'"),
            ("d,m,input,usd,1000,1,,\n", "per is 1000"),
            ("d,m,inptu,usd,1000000,1,,\n", "unknown meter 'inptu'"),
            ("d,m,input,usd,1000000,1e3,,\n", "not a rate"),
            ("d,m,input,usd,1000000,,,\n", "not a rate"),
            ("d,,input,usd,1000000,1,,\n", "needs a model"),
            ("d,m,tool:web_search,usd,1,1,,\n", "leave model empty"),
            ("d,m,input,usd,1000000,1,,\nd,m,input,usd,1000000,2,,\n", "two 'input' rows"),
            ("d,m,input,usd,1000000,1,,\n", "no 'output' row"),
            ("d,m,input,usd,1000000,1,5,\nd,m,output,usd,1000000,1,6,\n", "share from and source"),
            ("d,m,input,usd\n", "fields"),
            ("", "no prices"),
        ] {
            let err = parse(format!("{HEADER}{body}").as_bytes()).expect_err(body);
            assert!(err.contains(want), "{body:?}: wanted {want:?} in {err:?}");
            assert!(body.is_empty() || err.contains("line"), "{body:?} names its line: {err}");
        }
        let typo = parse(b"provider,model,meter,unit,per,rate,sorce\nd,m,input,usd,1000000,1,x\n").unwrap_err();
        assert!(typo.contains("sorce"), "a misspelled column is refused, not ignored: {typo}");
    }
}
