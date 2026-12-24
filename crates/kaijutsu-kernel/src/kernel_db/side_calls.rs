//! `side_calls`: provider calls made outside a turn. See `runtime::side_calls`.

use rusqlite::params;

use kaijutsu_types::ContextId;

use super::{KernelDb, KernelDbError, KernelDbResult, RawUsage, blob_param, read_context_id};

/// One call to record.
#[derive(Debug, Clone)]
pub struct NewSideCall<'a> {
    pub context_id: Option<ContextId>,
    pub role: &'a str,
    pub provider: &'a str,
    pub model: &'a str,
    /// The model the reply named, when it named one.
    pub served_model: Option<&'a str>,
    pub started_at: i64,
    /// `None` when the reply did not report it: unknown, never zero.
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    /// The raw counts; only its cache and reasoning counts are read here.
    pub counts: RawUsage,
    /// What the provider said the call cost, in dollars.
    pub reported_usd: Option<f64>,
}

/// How the cost of a group of calls can be known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SideCost {
    /// The provider's own figure, in micro-dollars.
    Reported(u64),
    /// Token counts, and the price in force for them if there is one.
    Counted { usage: RawUsage, price_id: Option<i64> },
    /// No cost was reported, and a count is missing.
    Unknown,
}

/// A context's calls in one role on one model, summed where their cost is
/// known the same way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SideCallGroup {
    pub context_id: ContextId,
    pub role: String,
    pub provider: String,
    pub model: String,
    pub calls: u64,
    pub cost: SideCost,
}

impl KernelDb {
    /// Record one call. Refuses a reported cost that is negative or not a number.
    pub fn insert_side_call(&self, call: &NewSideCall<'_>) -> KernelDbResult<()> {
        let reported = match call.reported_usd {
            None => None,
            Some(usd) if usd.is_finite() && (0.0..1_000_000.0).contains(&usd) => Some((usd * 1e6).round() as i64),
            Some(usd) => return Err(KernelDbError::Validation(format!("a reported cost of {usd} dollars is not usable"))),
        };
        let reported_any = call.input_tokens.is_some() || call.output_tokens.is_some();
        let detail = |n: u64| reported_any.then_some(n as i64);
        self.conn.execute(
            "INSERT INTO side_calls (context_id, role, provider, model, served_model, started_at,
                input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, cache_write_1h_tokens,
                reasoning_tokens, reported_cost_micros)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                call.context_id.as_ref().map(|c| c.as_bytes().to_vec()),
                call.role,
                call.provider,
                call.model,
                call.served_model,
                call.started_at,
                call.input_tokens.map(|n| n as i64),
                call.output_tokens.map(|n| n as i64),
                detail(call.counts.cache_read),
                detail(call.counts.cache_write),
                detail(call.counts.cache_write_1h),
                detail(call.counts.reasoning),
                reported,
            ],
        )?;
        Ok(())
    }

    /// The calls about one context, or about every context, summed per context,
    /// role, model, how their cost is known, and the price in force when each
    /// started. Calls about no context are left out.
    pub fn side_call_groups(&self, context: Option<ContextId>) -> KernelDbResult<Vec<SideCallGroup>> {
        // Two filters rather than `?1 IS NULL OR`, which would not use the index.
        let filter = if context.is_some() { "s.context_id = ?1" } else { "s.context_id IS NOT NULL" };
        let mut stmt = self.conn.prepare(&format!(
            "SELECT role, provider, model, known, price_id, COUNT(*), COALESCE(SUM(reported_cost_micros), 0),
                    COALESCE(SUM(input_tokens), 0), COALESCE(SUM(output_tokens), 0), COALESCE(SUM(cache_read_tokens), 0),
                    COALESCE(SUM(cache_write_tokens), 0), COALESCE(SUM(cache_write_1h_tokens), 0),
                    COALESCE(SUM(reasoning_tokens), 0), context_id
             FROM (
                SELECT s.*,
                       CASE WHEN s.reported_cost_micros IS NOT NULL THEN 'reported'
                            WHEN s.input_tokens IS NULL OR s.output_tokens IS NULL THEN 'unknown'
                            ELSE 'counted' END AS known,
                       (SELECT p.price_id FROM model_prices p
                         WHERE p.provider = s.provider AND p.model = s.model AND p.effective_from <= s.started_at
                         ORDER BY p.effective_from DESC, p.price_id DESC LIMIT 1) AS price_id
                FROM side_calls s WHERE {filter}
             )
             GROUP BY context_id, role, provider, model, known, price_id
             ORDER BY context_id, role, provider, model, known, price_id",
        ))?;
        let bound = context.map(|c| blob_param(c.as_bytes()).to_vec());
        let rows = stmt.query_map(rusqlite::params_from_iter(bound), |row| {
            let sum = |at: usize| row.get::<_, i64>(at).map(|n| n.max(0) as u64);
            let known: String = row.get(3)?;
            let cost = match known.as_str() {
                "reported" => SideCost::Reported(sum(6)?),
                "unknown" => SideCost::Unknown,
                _ => SideCost::Counted {
                    usage: RawUsage {
                        input: sum(7)?,
                        output: sum(8)?,
                        cache_read: sum(9)?,
                        cache_write: sum(10)?,
                        cache_write_1h: sum(11)?,
                        reasoning: sum(12)?,
                    },
                    price_id: row.get(4)?,
                },
            };
            Ok(SideCallGroup { context_id: read_context_id(row, 13)?, role: row.get(0)?, provider: row.get(1)?, model: row.get(2)?, calls: sum(5)?, cost })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }
}
