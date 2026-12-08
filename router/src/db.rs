use std::{
    borrow::Cow,
    env,
    str::FromStr,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::json;
// Named directly rather than through the `crate::sqlx` shim: the shim exists to
// keep the sqlx-core/sqlx-postgres split out of call sites, and [`admit_key_mint`]
// is the only place in the crate that needs a bare connection handle.
use crate::provider::{ModelRates, UsageGap};
use sqlx_postgres::PgConnection;
use uuid::Uuid;

use crate::{
    auth::AuthenticatedKey,
    estimator::OutputPercentiles,
    openai::{
        FINISH_REASON_SYNTHETIC, OpenAiUsage, PromptTokenDetails, TaskSignature,
        finish_reason_source_from_keyword, usage_cost,
    },
    priority::Priority,
    sqlx::{
        self, PgPool, SqlStr,
        migrate::{Migration, MigrationType, Migrator},
        postgres::{PgConnectOptions, PgPoolOptions, PgSslMode},
    },
};

/// One segment's clamp-loss evidence in two windows (design doc:
/// "Auto-revert triggers on dollars, not rates"): the trigger window (7
/// days, the spec's thresholds) and the re-derivation window (trigger +
/// cooldown), which is what makes a revert a verdict the database can
/// always re-derive — evidence that tripped a mark stays visible for at
/// least as long as the mark it justified, so a restart can never shorten
/// a revert (it can only be conservative). Only learned-basis rows count:
/// a cold row cannot clamp-lose by construction (its reservation was the
/// byte bound the bill is clamped to).
#[derive(Clone, Debug, PartialEq)]
pub struct SegmentClampStats {
    pub loss_7d_usd: Decimal,
    pub max_row_loss_7d_usd: Decimal,
    pub clamped_rows_7d: i64,
    pub learned_rows_7d: i64,
    /// The same aggregates over the 14-day re-derivation window.
    pub loss_14d_usd: Decimal,
    pub max_row_loss_14d_usd: Decimal,
    pub clamped_rows_14d: i64,
    pub learned_rows_14d: i64,
}

/// Background-only, like the percentile scan: the revert evaluator runs on
/// the refresher's cadence, never on a request.
pub async fn segment_clamp_stats(
    pool: &PgPool,
    task_signature: &str,
    task_signature_scheme: i16,
) -> Result<SegmentClampStats, sqlx::Error> {
    let row = sqlx::query_as::<_, (Decimal, Decimal, i64, i64, Decimal, Decimal, i64, i64)>(
        r#"
        SELECT
            COALESCE(SUM(GREATEST(0, cost_usd - reserved_cost_usd))
                FILTER (WHERE ts >= NOW() - INTERVAL '7 days'), 0),
            COALESCE(MAX(GREATEST(0, cost_usd - reserved_cost_usd))
                FILTER (WHERE ts >= NOW() - INTERVAL '7 days'), 0),
            COUNT(*) FILTER (WHERE cost_usd > reserved_cost_usd
                AND ts >= NOW() - INTERVAL '7 days'),
            COUNT(*) FILTER (WHERE ts >= NOW() - INTERVAL '7 days'),
            COALESCE(SUM(GREATEST(0, cost_usd - reserved_cost_usd)), 0),
            COALESCE(MAX(GREATEST(0, cost_usd - reserved_cost_usd)), 0),
            COUNT(*) FILTER (WHERE cost_usd > reserved_cost_usd),
            COUNT(*)
        FROM usage_events
        WHERE task_signature = $1::CHAR(16)
          AND task_signature_scheme = $2
          AND estimator_basis = 'learned'
          AND ts >= NOW() - INTERVAL '14 days'
        "#,
    )
    .bind(task_signature)
    .bind(task_signature_scheme)
    .fetch_one(pool)
    .await?;
    let (
        loss_7d_usd,
        max_row_loss_7d_usd,
        clamped_rows_7d,
        learned_rows_7d,
        loss_14d_usd,
        max_row_loss_14d_usd,
        clamped_rows_14d,
        learned_rows_14d,
    ) = row;
    Ok(SegmentClampStats {
        loss_7d_usd,
        max_row_loss_7d_usd,
        clamped_rows_7d,
        learned_rows_7d,
        loss_14d_usd,
        max_row_loss_14d_usd,
        clamped_rows_14d,
        learned_rows_14d,
    })
}

/// The user a segment belongs to. Segments are user-scoped by construction
/// (the user id is inside the signature hash), so any row's owner is THE
/// owner; `None` only when the segment has no settled rows at all.
pub async fn segment_user(
    pool: &PgPool,
    task_signature: &str,
    task_signature_scheme: i16,
) -> Result<Option<Uuid>, sqlx::Error> {
    sqlx::query_scalar::<_, Uuid>(
        r#"
        SELECT k.user_id
        FROM usage_events e
        JOIN api_keys k ON k.id = e.api_key_id
        WHERE e.task_signature = $1::CHAR(16)
          AND e.task_signature_scheme = $2
        LIMIT 1
        "#,
    )
    .bind(task_signature)
    .bind(task_signature_scheme)
    .fetch_optional(pool)
    .await
}

/// One user's summed clamp loss across ALL their segments: the trigger
/// window (trailing 30 days) and the 37-day re-derivation window (trigger +
/// cooldown), same contract as [`segment_clamp_stats`]. The per-user
/// aggregate exists because segments are user-scoped: re-slicing traffic
/// into new segments cannot escape it.
pub async fn user_clamp_loss(
    pool: &PgPool,
    user_id: Uuid,
) -> Result<(Decimal, Decimal), sqlx::Error> {
    sqlx::query_as::<_, (Decimal, Decimal)>(
        r#"
        SELECT
            COALESCE(SUM(GREATEST(0, e.cost_usd - e.reserved_cost_usd))
                FILTER (WHERE e.ts >= NOW() - INTERVAL '30 days'), 0),
            COALESCE(SUM(GREATEST(0, e.cost_usd - e.reserved_cost_usd)), 0)
        FROM usage_events e
        JOIN api_keys k ON k.id = e.api_key_id
        WHERE k.user_id = $1
          AND e.estimator_basis = 'learned'
          AND e.ts >= NOW() - INTERVAL '37 days'
        "#,
    )
    .bind(user_id)
    .fetch_one(pool)
    .await
}

/// The estimator's output-percentile scan (design doc: "Cost estimator";
/// rollout Stage 3b): one SQL aggregate over settled rows — never ML, and
/// never run on the request path (only the background refresher calls this).
///
/// `candidate_id: None` is the candidate-agnostic per-signature cell.
/// `task_signature_scheme` is a hard filter because signature values are not
/// comparable across schemes (migration 0007); pre-0007 rows carry a NULL
/// scheme and are deliberately invisible to a current-scheme cell.
///
/// Only `status = 200` rows train the estimator: a settled non-200 row's
/// output count reflects a failure shape, not what a completion of this
/// segment costs. Served by `usage_events_signature_candidate_idx`
/// (migration 0004; partial over non-NULL signatures) — which requires the
/// `$1::CHAR(16)` cast: the column is CHAR(16) (bpchar), and a TEXT-typed
/// parameter would make the planner cast the COLUMN to text, structurally
/// disqualifying the bpchar-opclass index and turning every cell refresh
/// into a sequential scan of an append-only, ever-growing table.
///
/// Returns `None` when the window holds no rows at all.
pub async fn output_token_percentiles(
    pool: &PgPool,
    task_signature: &str,
    task_signature_scheme: i16,
    candidate_id: Option<&str>,
) -> Result<Option<OutputPercentiles>, sqlx::Error> {
    let row = sqlx::query_as::<_, (Option<Vec<f64>>, i64)>(
        r#"
        SELECT
            percentile_cont(ARRAY[0.5, 0.9, 0.99])
                WITHIN GROUP (ORDER BY output_tokens::FLOAT8),
            COUNT(*)
        FROM usage_events
        WHERE task_signature = $1::CHAR(16)
          AND task_signature_scheme = $2
          AND ($3::TEXT IS NULL OR candidate_id = $3)
          AND status = 200
          AND ts >= NOW() - INTERVAL '14 days'
        "#,
    )
    .bind(task_signature)
    .bind(task_signature_scheme)
    .bind(candidate_id)
    .fetch_one(pool)
    .await?;
    let (percentiles, rows) = row;
    let Some(percentiles) = percentiles else {
        return Ok(None);
    };
    let [p50, p90, p99] = percentiles[..] else {
        // Three fractions in, three quantiles out; anything else is a broken
        // aggregate and reads as no measurement rather than a wrong one.
        return Ok(None);
    };
    Ok(Some(OutputPercentiles {
        p50,
        p90,
        p99,
        rows,
    }))
}

/// Which sizing produced a reservation (migration 0004 `estimator_basis`).
/// `Cold` is the byte bound — the permanent fallback; `Learned` is the
/// estimator-sized bound (rollout Stage 4). `quote` exists in the column's
/// CHECK constraint but no code path can produce it until its gated stage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReservationBasis {
    Cold,
    Learned,
}

impl ReservationBasis {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cold => "cold",
            Self::Learned => "learned",
        }
    }

    fn from_keyword(keyword: &str) -> Self {
        // Anything unrecognized reads as cold — the permanent fallback and
        // the truthful reading of an intent written by an older build.
        match keyword {
            "learned" => Self::Learned,
            _ => Self::Cold,
        }
    }
}

fn default_estimator_basis() -> String {
    ReservationBasis::Cold.as_str().to_owned()
}

#[derive(Clone, Debug)]
pub struct UsageRecord {
    pub tier: String,
    pub upstream_provider: String,
    pub upstream_model: String,
    pub usage: OpenAiUsage,
    /// What this request costs BEFORE the monthly BYOK allowance is applied:
    /// the catalog price on the house lane, and 5% of it on a BYOK attempt.
    ///
    /// On the house lane this is the final charge and nothing below touches it.
    /// On a BYOK attempt it is a CEILING — [`settle_once`] recomputes the charge
    /// under the per-user advisory lock, where the month's consumed allowance
    /// can be read without a race, and the recomputed figure is never larger
    /// than this one because the allowance can only ever reduce a fee. That
    /// ordering matters: the reservation was sized against this ceiling, so a
    /// settle can only come in under what admission verified.
    pub cost_usd: Decimal,
    /// What the same usage would have cost at catalog rates, on a request that
    /// dispatched on the customer's own credential (migration 0027).
    ///
    /// `Some` exactly when `telemetry.byok` is `Some(true)`. It is the basis the
    /// monthly allowance is consumed in, and it is carried separately from
    /// `cost_usd` because `cost_usd` has already had the fee rate applied and
    /// the allowance is denominated in list price, not in fees.
    pub byok_catalog_usd: Option<Decimal>,
    pub latency_ms: i32,
    pub status: i16,
    pub telemetry: RequestTelemetry,
    pub attempts: Vec<AttemptRecord>,
}

/// The estimate-and-select telemetry captured on the append-only
/// `usage_events` row at settle (migration 0004). Every field is written at
/// INSERT time only; the reservation provenance (task signature, reserved
/// output/cost, estimator basis) rides [`UsageSession`] from admission because
/// the reservation row is destroyed by the settle `DELETE...RETURNING`.
///
/// Priority and declared-validator columns are Stage-1-inert (the knob and
/// validators ship in later stages) and are always written NULL here.
#[derive(Clone, Debug)]
pub struct RequestTelemetry {
    // Raw request-shape features, persisted so task signatures can be
    // re-bucketed retroactively. Prompt content itself is never persisted.
    pub requested_max_tokens: i32,
    pub stream: bool,
    pub prompt_bytes: i64,
    pub message_count: i32,
    pub tool_count: i32,
    // Candidate provenance for the row: the served candidate, or the last one
    // tried when the request died mid-walk. `None` only where
    // upstream_provider/upstream_model themselves carry a sentinel because no
    // candidate had been selected ('fallback-chain', 'none'/'client-disconnected').
    pub candidate_id: Option<String>,
    pub basis_rates: Option<ModelRates>,
    pub sell_rates: ModelRates,
    // Outcome labels; `None` where no completion was produced.
    pub finish_reason: Option<String>,
    /// Where `finish_reason` came from: `"upstream"` when the provider gave
    /// its own stop reason, `"synthetic"` when the router inferred one from
    /// token arithmetic. Migration 0004 reserved exactly these two tokens and
    /// constrains the column to them, so estimator training can separate
    /// ground truth from the heuristic instead of silently mixing them.
    /// `None` whenever `finish_reason` is `None`.
    pub finish_reason_source: Option<&'static str>,
    pub shape_ok: Option<bool>,
    /// Why a stream settled with no usage, when that is what happened
    /// (`"include_usage_ignored"` / `"done_missing"`; migration 0020).
    /// Written on the free lane too, which records no attempt rows and so had
    /// nowhere else to leave the fact.
    pub usage_gap: Option<&'static str>,
    // The resolved priority knob (rollout Stage 3a). `None` only when
    // replaying a settlement intent persisted before the knob shipped —
    // exactly migration 0004's "NULL = row predates the knob". The live path
    // always resolves one, `balanced` being the default.
    pub priority: Option<Priority>,
    /// Whether the served attempt dispatched on the CUSTOMER's own provider
    /// credential and was therefore charged the BYOK fee rather than the
    /// catalog price (migration 0026).
    ///
    /// `None` means the row predates BYOK — the same reading migration 0026
    /// gives the nullable column, and the same reading `priority` above has for
    /// its own era. It is deliberately not `bool`: `usage_events` rejects
    /// UPDATE, so a `false` written here for a settlement intent persisted
    /// before this field existed could never be corrected, and it would assert
    /// something nobody recorded.
    pub byok: Option<bool>,
}

impl RequestTelemetry {
    /// The served attempt's COGS for the settled row.
    ///
    /// Prefer the served attempt's own priced basis over re-pricing the settled
    /// usage: on the router-owned walk they agree by construction, and where
    /// they do not it is because the delivery went unmetered and the customer
    /// was billed nothing (`StreamDelivery::settled_usage`). Re-pricing the
    /// billed usage there would report ZeroRouter's cost for that delivery as
    /// zero while the attempt row carries a floor for it, so the request's real
    /// COGS would appear on neither side of
    /// `cost_usd - cost_basis_usd - attempts_cost_basis_usd`.
    ///
    /// With no served attempt this falls back to pricing the settled usage,
    /// which is what those paths have always done. That set shrank when the
    /// non-streaming walk was unrolled into the router: the buffered success
    /// path now records a served attempt of its own, so it reads
    /// `served.cost_basis_usd` like the streaming path does. What is left on
    /// the fallback is the terminals that recorded no served attempt — the
    /// three `api::WalkTerminal` settles, the non-streaming metering-gap branch
    /// (`served = false`, because the body is discarded and the customer gets a
    /// 503), and the streaming terminals that delivered nothing.
    ///
    /// No money moved when that set shrank, and it is worth saying why rather
    /// than leaving it to be re-derived: `AttemptTokens::measured(usage)
    /// .priceable()` reconstructs exactly the prompt/cached/completion figures
    /// the fallback would have priced, and both arms price them at the same
    /// `candidate.rates`. The two arms agree by construction on that path;
    /// `non_streaming_attribution_survives_a_retry_on_the_primary` pins the
    /// value.
    fn cost_basis(&self, record: &UsageRecord) -> Option<Decimal> {
        record
            .attempts
            .iter()
            .find(|attempt| attempt.served)
            .map_or_else(
                || {
                    // `and_then`: unpriceable basis rates leave this NULL —
                    // "not captured" — rather than reporting the request's COGS
                    // as zero, which would overstate margin by the whole basis.
                    self.basis_rates
                        .and_then(|rates| usage_cost(rates, record.usage))
                },
                |served| served.cost_basis_usd,
            )
    }
}

/// What is known about one attempt's token consumption.
///
/// The three dimensions are independently optional because they are
/// independently knowable, and `request_attempts` has had three independently
/// nullable columns since migration 0004. An abandoned stream is the case that
/// forces it: the per-chunk `token_count` gives an OUTPUT floor and says
/// nothing whatever about the prompt the attempt certainly consumed. Collapsing
/// that into one `Option<OpenAiUsage>` meant writing `input_tokens = 0` — the
/// ledger asserting an upstream call consumed no prompt, which is never true of
/// a dispatched attempt.
///
/// `None` is written as SQL NULL, the ledger's word for "not captured". Zero is
/// reserved for "measured, and it was zero".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AttemptTokens {
    pub input: Option<u64>,
    pub cached_input: Option<u64>,
    /// Prompt tokens this attempt WROTE into the upstream's cache.
    ///
    /// Carried for the same reason `cached_input` is: attempt COGS is priced
    /// by `usage_cost` from these numbers, and a cache write costs 1.25x a
    /// fresh read on the lanes that price it. An attempt that lost the
    /// distinction would report a COGS 25% under what the invoice says on
    /// exactly the requests this dimension exists for.
    pub cache_write_input: Option<u64>,
    pub output: Option<u64>,
}

impl AttemptTokens {
    /// Every dimension measured, from an upstream usage report.
    #[must_use]
    pub fn measured(usage: OpenAiUsage) -> Self {
        Self {
            input: Some(usage.prompt_tokens),
            cached_input: Some(usage.cached_input_tokens()),
            cache_write_input: Some(usage.cache_write_tokens()),
            output: Some(usage.completion_tokens),
        }
    }

    /// Nothing measured: the upstream reported no usage and the attempt
    /// produced no chunk-level floor either.
    #[must_use]
    pub fn unknown() -> Self {
        Self::default()
    }

    /// An output floor from the per-chunk `token_count` a stream already
    /// reports, with the prompt side left unknown. See
    /// `api::attempt_tokens` for why the prompt side stays NULL rather
    /// than borrowing the reservation's byte bound.
    #[must_use]
    pub fn output_floor(output: u64) -> Self {
        Self {
            output: Some(output),
            ..Self::default()
        }
    }

    /// The usage to price this attempt's COGS from, or `None` when nothing at
    /// all is known. Unknown dimensions price as zero — a known-partial cost is
    /// a floor, which is why anything but [`Self::measured`] marks the
    /// request's `attempts_cost_basis_complete` FALSE.
    #[must_use]
    pub fn priceable(self) -> Option<OpenAiUsage> {
        self.input
            .or(self.cached_input)
            .or(self.cache_write_input)
            .or(self.output)?;
        let input = self.input.unwrap_or(0);
        let cached = self.cached_input.unwrap_or(0).min(input);
        let written = self.cache_write_input.unwrap_or(0).min(input - cached);
        let output = self.output.unwrap_or(0);
        Some(OpenAiUsage {
            prompt_tokens: input,
            completion_tokens: output,
            total_tokens: input.saturating_add(output),
            prompt_tokens_details: (cached > 0 || written > 0).then_some(PromptTokenDetails {
                cached_tokens: cached,
                cache_write_tokens: written,
            }),
        })
    }

    /// Whether every dimension is known. Only a fully measured attempt can
    /// contribute to a COGS sum that claims to be a total.
    #[must_use]
    pub fn is_complete(self) -> bool {
        self.input.is_some()
            && self.cached_input.is_some()
            && self.cache_write_input.is_some()
            && self.output.is_some()
    }
}

/// One row of the append-only `request_attempts` walk ledger (migration
/// 0004), buffered in memory during the router-owned streaming walk and
/// inserted in the same transaction as the `usage_events` row, after it.
#[derive(Clone, Debug)]
pub struct AttemptRecord {
    pub attempt_no: i16,
    pub started_at: DateTime<Utc>,
    pub candidate_id: String,
    pub upstream_provider: String,
    pub upstream_model: String,
    pub outcome: String,
    /// TRUE on the one attempt whose model output reached the customer and
    /// which the settled row is therefore priced from.
    ///
    /// This is the ledger's cost-attribution switch, and exactly one place
    /// counts each attempt's COGS: the served attempt through
    /// `usage_events.cost_basis_usd`, every other attempt through
    /// `usage_events.attempts_cost_basis_usd`. It used to be FALSE on the
    /// timeout and shutdown terminals even when that attempt's output had been
    /// delivered and billed, so its COGS was counted on BOTH sides at once —
    /// understating margin while the walk ledger simultaneously claimed no
    /// candidate had served the request.
    pub served: bool,
    pub latency_ms: i32,
    pub tokens: AttemptTokens,
    /// Whether the known token dimensions come from the per-chunk `token_count`
    /// floor rather than an upstream usage report.
    pub tokens_estimated: bool,
    pub cost_basis_usd: Option<Decimal>,
    pub finish_reason: Option<String>,
    pub validator_kind: Option<String>,
}

impl AttemptRecord {
    /// Whether this attempt's COGS is a measurement rather than a floor or a
    /// blank. Drives `usage_events.attempts_cost_basis_complete`.
    fn cogs_is_measured(&self) -> bool {
        self.cost_basis_usd.is_some() && self.tokens.is_complete() && !self.tokens_estimated
    }
}

/// The non-serving attempts' COGS, and whether that number is the whole story.
///
/// Both fields are `None` only when no attempts were recorded at all. When
/// attempts exist but none of them lost (a single-attempt request that served),
/// the sum is a genuine zero and `complete` is TRUE: there were no losing
/// attempts, which is a different statement from not knowing what they cost.
///
/// # A reading boundary in the data, not in the code
///
/// A first-try non-streaming success used to record no attempts at all and so
/// settled `(NULL, NULL)` — "unknown". Since the walk was unrolled into the
/// router it records its served attempt, so the same request shape now settles
/// `(0, TRUE)` — "there were no losing attempts", which is migration 0007's
/// intended reading (`0007_ledger_honesty.sql:44-52`) and the one the streaming
/// path already wrote. Nothing about the request changed; what changed is that
/// the ledger can now tell the two apart. Anyone comparing
/// `attempts_cost_basis_usd` across that commit is comparing a NULL that meant
/// "no rows" with a zero that means "no losses", and must not read the change
/// as COGS appearing or disappearing.
struct AttemptCogs {
    total: Option<Decimal>,
    complete: Option<bool>,
}

impl AttemptCogs {
    fn summarize(attempts: &[AttemptRecord]) -> Self {
        if attempts.is_empty() {
            return Self {
                total: None,
                complete: None,
            };
        }
        let losing = attempts.iter().filter(|attempt| !attempt.served);
        let mut total = Decimal::ZERO;
        let mut complete = true;
        for attempt in losing {
            total += attempt.cost_basis_usd.unwrap_or(Decimal::ZERO);
            complete &= attempt.cogs_is_measured();
        }
        Self {
            total: Some(total),
            complete: Some(complete),
        }
    }
}

fn rates_snapshot(rates: &ModelRates) -> String {
    json!({
        "input_per_mtok": rates.input_per_mtok,
        "cached_input_per_mtok": rates.cached_input_per_mtok,
        // Serialized as `null` on every lane that does not price the dimension,
        // which is what the other three optional-looking keys already do. A
        // snapshot is the ledger's record of the rate table a row was billed
        // at, so a dimension the biller reads has to appear in it even when it
        // is absent — a key that is silently missing on some rows and present
        // on others cannot be told from a schema change later.
        "cache_write_per_mtok": rates.cache_write_per_mtok,
        "output_per_mtok": rates.output_per_mtok,
    })
    .to_string()
}

/// The outcome of a cap/credit admission decision.
///
/// # Quota model
///
/// Velocity counts UNCACHED work: settled rows contribute
/// `input - cached_input + output`, never raw input. Agent traffic re-sends
/// its whole history every tool-loop turn, and with provider prompt caching
/// ~97% of that input is cache reads costing a tenth of fresh tokens — the
/// dogfooded ZeroClaw loop measured 17.6k input/turn of which ~17.2k was
/// cached, so raw accounting capped a 100k/min key at five turns a minute.
/// Uncached accounting gives cache-friendly loops their real headroom while
/// an uncacheable blast still meets the full cap. In-flight reservations
/// still count at their requested size: cached-ness is unknowable until the
/// upstream answers, so flight stays conservative and settlement corrects
/// to truth (`cached_input_tokens` is clamped to `input_tokens` at write).
///
/// Spend and velocity are enforced at TWO scopes and the tighter one wins:
///
/// * **per key** — the presenting key's own settled + in-flight usage against
///   its own `api_keys.spend_cap_usd` / `velocity_cap_tokens_per_min`. This is
///   B0's original check, unchanged.
/// * **per user** — every key the owning user holds, settled + in-flight,
///   against a ceiling *derived* from the same columns: the largest cap
///   configured on any of the user's live keys.
///
/// The user scope exists because keys are free and churnable (`disable_key` is
/// a flag flip, `portal::disable_key`), so a per-key-only quota is reset by
/// minting a new key and multiplied by holding several at once. Counting a
/// user's whole key set closes both.
///
/// The ceiling is **derived, not configured**: the schema has no per-user cap
/// column and this change deliberately adds no configuration surface for one.
/// Taking the maximum over the user's live keys means minting more keys can
/// never raise the ceiling past what one key could already reach, while a
/// single-key user's behavior is unchanged (the maximum is that key's own cap).
pub enum UsageAdmission {
    Allowed(UsageSession),
    Unauthorized,
    SpendExceeded,
    VelocityExceeded,
    InsufficientCredits,
    /// The owning account is frozen (migration 0009) — a Stripe chargeback, or
    /// an operator's deliberate hold. Distinct from
    /// [`Self::InsufficientCredits`] on purpose: a frozen account is refused
    /// however much credit it holds, and topping up does not clear it.
    AccountFrozen,
    /// The presenting key has spent its own `credit_limit_usd` for the current
    /// [`CreditLimitWindow`] (migration 0023).
    ///
    /// Distinct from all three of its neighbours, and each distinction is
    /// load-bearing for a caller deciding what to do next:
    ///
    /// * not [`Self::SpendExceeded`] — that is the operator's ceiling, which
    ///   the customer cannot raise. This one they set themselves and can raise
    ///   from the portal.
    /// * not [`Self::InsufficientCredits`] — the account may hold plenty of
    ///   credit. Buying more does not clear this, and a client told
    ///   "insufficient credits" would reasonably try.
    /// * not [`Self::Unauthorized`] — the key is live and valid. It has a
    ///   budget and has spent it.
    KeyCreditLimitExceeded,
}

/// The calendar cadence at which a key's `credit_limit_usd` allowance resets
/// (migration 0023).
///
/// `None` at every carrier — the column, the wire, and admission's own
/// `Option<CreditLimitWindow>` — means the limit never resets: a lifetime cap
/// on the key. That is why this enum has three variants rather than a fourth
/// `Never`: the absence of a cadence IS the lifetime case, and giving it a
/// second spelling would let a row say "never" two ways.
///
/// Windows are CALENDAR windows in UTC, never rolling ones. A rolling window
/// cannot be answered from a bucket at all — it is the same property that keeps
/// the velocity ceiling out of a rollup — and "$20 a day" means the day.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CreditLimitWindow {
    Daily,
    Weekly,
    Monthly,
}

impl CreditLimitWindow {
    /// Parse the text a nullable database column carries. The words are exactly
    /// the enum's serde names and exactly migration 0023's CHECK constraint, so
    /// a window read from a row and one deserialized from the portal's request
    /// body can never disagree.
    #[must_use]
    pub fn from_keyword(keyword: &str) -> Option<Self> {
        match keyword {
            "daily" => Some(Self::Daily),
            "weekly" => Some(Self::Weekly),
            "monthly" => Some(Self::Monthly),
            _ => None,
        }
    }

    /// The keyword this window writes wherever it is stored or echoed.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Daily => "daily",
            Self::Weekly => "weekly",
            Self::Monthly => "monthly",
        }
    }
}

pub struct UsageSession {
    pool: PgPool,
    /// The id this request is known by end to end: the `x-request-id` the
    /// response carries, and the `usage_events.request_id` its row is keyed by.
    ///
    /// On the RESERVED lane it is also the `usage_reservations` row's own id,
    /// and that identity is load-bearing — the settle `DELETE ... RETURNING`
    /// and the UNIQUE metering key are the same value, which is the whole of
    /// exactly-once. On the FREE lane (edge mode, stage 3) no reservation row
    /// exists, so the id is minted at admission and means only "this request";
    /// the shape is deliberately identical so nothing downstream can tell the
    /// lanes apart by their ids.
    request_id: Uuid,
    api_key_id: Uuid,
    user_id: Uuid,
    require_credits: bool,
    /// The output-token bound this request is measured against — what
    /// admission reserved on the reserved lane, and the request's own
    /// requested ceiling on the free lane.
    output_bound: i32,
    /// The reservation this session must settle, or `None` on the FREE lane,
    /// where admission took none (edge mode, stage 3:
    /// `docs/design/edge-mode-local-rung.md`).
    ///
    /// `None` is the single structural fact the free lane rests on: settlement
    /// is reached only through [`Reservation`], so a session that holds no
    /// reservation cannot debit a balance, cannot write a settled row, and
    /// cannot consume a reservation that does not exist. It is not a flag that
    /// a later branch consults and might forget — there is nothing to settle
    /// WITH.
    reservation: Option<Reservation>,
}

/// Reservation provenance copied into the ledger at settle.
///
/// The `usage_reservations` row is destroyed by the settle DELETE...RETURNING,
/// so these must be carried in memory from admission. The signature travels as
/// a whole [`TaskSignature`] so the scheme that computed it and the tool digest
/// it was computed from land on the same row as the key itself (migration
/// 0007) — a key with no provenance cannot be re-keyed later.
struct Reservation {
    task_signature: TaskSignature,
    reserved_cost_usd: Decimal,
    estimator_basis: ReservationBasis,
}

/// One candidate reservation size: what admission would check the caps and the
/// prepaid balance against if it chose this sizing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReservationSize {
    /// Input + output token bound, checked against the velocity caps.
    pub total_tokens: i64,
    /// The output-token bound alone, carried to settle as provenance.
    pub output_tokens: i64,
    /// Sell-price ceiling, checked against the spend caps and the balance.
    pub cost_usd: Decimal,
}

/// The sizings admission chooses between, and the reason the choice is made
/// here rather than at the call site.
///
/// The estimator's learned sizing is decided in `chat_completions` from the
/// segment's warm percentiles. It cannot also decide whether the user is
/// running enough concurrent requests for that sizing to be safe, because that
/// count is only trustworthy under the per-user advisory lock — which
/// admission takes, and the caller does not hold. So the caller offers both
/// sizings and admission picks one with the count in hand.
pub struct ReservationSizing {
    /// The estimator's sizing, when every Stage-4 gate passed. `None` means
    /// the caller already decided on the full ceiling and there is nothing to
    /// choose between.
    pub learned: Option<ReservationSize>,
    /// The full requested ceiling — today's cold sizing, and the fallback the
    /// concurrency gate reverts to.
    pub full: ReservationSize,
}

impl ReservationSizing {
    /// A request that is not eligible for learned sizing at all.
    #[must_use]
    pub fn cold(full: ReservationSize) -> Self {
        Self {
            learned: None,
            full,
        }
    }
}

/// What admission needs to know about a request's bring-your-own-key posture to
/// decide what it must encumber (migration 0027).
///
/// # Why this decision is made under the lock and not at the call site
///
/// Exactly the argument [`ReservationSizing`] makes for learned sizing, applied
/// to a second quantity. The caller can measure this request — what it would
/// cost at catalog, and whether every rung would dispatch on a customer
/// credential — because those are pure facts about the route. What it cannot
/// measure is how much of the user's monthly allowance is left, because that
/// depends on rows other requests are writing right now, and the answer is only
/// trustworthy under the per-user advisory lock that admission holds and the
/// caller does not.
///
/// So the caller supplies the measurements and admission makes the decision,
/// which keeps the gates, the ordering, and the INSERT exactly where they were.
#[derive(Clone, Copy, Debug, Default)]
pub struct ByokReservation {
    /// This request's worst-case cost at CATALOG rates, when the route holds at
    /// least one candidate that would dispatch on a customer credential.
    ///
    /// `None` means the request cannot settle as BYOK at all, so it consumes no
    /// allowance and commits none. Present on any route with a covered
    /// candidate — not only a wholly-covered one — because a mixed route can
    /// still serve from its BYOK rung and consume allowance if it does. Being
    /// wrong in that direction only over-commits, which delays a zero
    /// reservation and never permits one that should not happen.
    pub catalog_basis: Option<Decimal>,
    /// Whether every rung of this route would dispatch on a customer credential
    /// with no path to a house one, so the settle can only ever price at the
    /// fee rate.
    ///
    /// This is the precondition for reserving nothing. A route that could serve
    /// from ZeroRouter's own credential — a mixed route, or one whose BYOK key
    /// may fall back — can settle at the full catalog price, which the
    /// allowance does not touch, so it must encumber for that possibility no
    /// matter how much allowance is left.
    pub wholly_byok: bool,
}

const DATABASE_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(5);
const RESERVATION_TTL: Duration = Duration::from_secs(20 * 60);

/// Live reservations a user may already hold and still have this request sized
/// by the estimator. At or above it, the request reserves the full requested
/// ceiling instead.
///
/// # The overrun this bounds
///
/// A learned reservation is floored at 25% of the request's own `max_tokens`
/// (design doc, "Use — reservation sizing only, never billing"), while the
/// FULL `max_tokens` still goes upstream: the reservation narrows, the
/// generation limit does not. One request therefore encumbers as little as a
/// quarter of what it may be delivered. Serially that is fine — settlement
/// bills metered actuals and the debit clamp makes any under-reservation
/// ZeroRouter's tail rather than the customer's. Concurrently it is not: k
/// same-shape requests admitted together encumber k/4 requests' worth of
/// balance while up to k requests' worth of tokens is generated, so at k = 4 a
/// user has prepaid for one request and may receive four (sol review #1).
///
/// The gate caps k rather than the ratio. At most this many live reservations
/// can have been sized learned, because the (N+1)th admission sees N live and
/// reverts; everything after it encumbers honestly. With the limit at 2 the
/// worst case is 2 x 0.75 = 1.5 requests' worth of unencumbered ceiling,
/// bounded and constant, instead of growing with the concurrency a caller
/// chooses.
///
/// This is a SIZING gate, never an admission gate: the request still runs. A
/// user who wants more concurrency gets it, and simply pays the full ceiling's
/// encumbrance for it — which is exactly what the pre-Stage-4 router did for
/// every request.
///
/// Not configurable. The money-policy constants in this file
/// (`RESERVATION_TTL`, `MAX_SETTLE_ATTEMPTS`) and in the estimator
/// (`RESERVATION_FLOOR_FRACTION`, `TAIL_GATE_RATIO`) are all plain constants;
/// the crate's env-var surface is deployment configuration (credentials, bind
/// address, feature groups), and this is not that.
pub const LEARNED_SIZING_CONCURRENCY_LIMIT: i64 = 2;

/// Settle transactions one request may run before it hands the durable intent
/// to the recovery sweep. Bounded on purpose: the client is already waiting
/// (streaming terminals settle before the error frame is written), so the
/// in-request budget exists to ride out a lock-timeout or a dropped connection,
/// not to outlast an outage. Everything longer than that is recovery's job.
const SETTLEMENT_ATTEMPTS: u32 = 3;

/// Backoff before the first in-request retry, tripled for the second. The whole
/// budget is under 200 ms of added latency in the worst case.
const SETTLEMENT_RETRY_BACKOFF: Duration = Duration::from_millis(50);

/// How long a settlement intent must sit before [`recover_owed_settlements`]
/// will replay it. Longer than the in-request retry budget by three orders of
/// magnitude, so the sweep cannot race a request that is still trying — and
/// even if it did, the settle is idempotent and the two serialize on the
/// per-user advisory lock.
const SETTLEMENT_RECOVERY_GRACE: Duration = Duration::from_secs(60);

/// Total settle attempts, in-request and recovery together, before a
/// reservation is quarantined for an operator instead of retried again.
const MAX_SETTLE_ATTEMPTS: i32 = 8;

/// Payload-format discriminant on [`SettlementIntent`]. A stored payload whose
/// version this build does not know is quarantined, never guessed at: the
/// alternative is deserializing an unknown shape into a wrong charge.
const SETTLEMENT_INTENT_VERSION: u8 = 1;

/// Why the expiry sweep parked a reservation that holds no settlement intent.
///
/// Written into `last_settle_error` because that is the only free-text column
/// `zerorouter admin owed-settlements` prints, and this class of row has no
/// settle failure to report — it never got as far as a settle. The wording
/// says what an operator has to do, because nothing automatic can: there is no
/// stored payload, so the amount owed has to come from the provider's own
/// usage records rather than from ZeroRouter.
const DISPATCHED_WITHOUT_INTENT: &str = "dispatched upstream but expired holding no settlement intent: inference was \
     delivered and its charge was never recorded; reconcile against the provider's \
     usage records";

pub async fn database_pool_from_env() -> Result<PgPool> {
    let pool = if let Ok(database_url) = env::var("DATABASE_URL") {
        let mut options = PgConnectOptions::from_str(&database_url)
            .map_err(|_| anyhow!("DATABASE_URL is invalid"))?;
        // The DATABASE_URL path is a developer convenience for a loopback
        // database. A non-loopback target must be at least as hardened as the
        // production DB_* path: verify-full TLS with the pinned CA. Otherwise
        // this branch would silently weaken the documented TLS invariant.
        if !is_loopback_host(options.get_host()) {
            let ssl_root_cert = env::var("DB_SSL_ROOT_CERT")
                .ok()
                .filter(|v| !v.trim().is_empty());
            let Some(ssl_root_cert) = ssl_root_cert else {
                bail!(
                    "DATABASE_URL points at a non-loopback host without DB_SSL_ROOT_CERT; \
                     use the DB_HOST/DB_* variables (which enforce verify-full TLS) for remote databases"
                );
            };
            options = options
                .ssl_mode(PgSslMode::VerifyFull)
                .ssl_root_cert(&ssl_root_cert);
        }
        PgPoolOptions::new()
            .max_connections(10)
            .acquire_timeout(DATABASE_ACQUIRE_TIMEOUT)
            .connect_with(options)
            .await
            .context("failed to connect using DATABASE_URL")?
    } else {
        let host = required_env("DB_HOST")?;
        let database = required_env("DB_NAME")?;
        let username = required_env("DB_USERNAME")?;
        let password = required_env("DB_PASSWORD")?;
        let ssl_root_cert = required_env("DB_SSL_ROOT_CERT")?;
        let port = env::var("DB_PORT")
            .unwrap_or_else(|_| "5432".to_owned())
            .parse::<u16>()
            .context("DB_PORT must be a valid TCP port")?;
        let options = PgConnectOptions::new()
            .host(&host)
            .port(port)
            .database(&database)
            .username(&username)
            .password(&password)
            .ssl_mode(PgSslMode::VerifyFull)
            .ssl_root_cert(&ssl_root_cert);
        PgPoolOptions::new()
            .max_connections(10)
            .acquire_timeout(DATABASE_ACQUIRE_TIMEOUT)
            .connect_with(options)
            .await
            .context("failed to connect using DB_HOST credentials")?
    };
    Ok(pool)
}

/// The registered migration set, as a value rather than inline in
/// [`migrate`], so a test can read the checksums the Migrator will compare
/// against `_sqlx_migrations` without touching a database.
///
/// A migration's checksum is the only thing standing between a dependency
/// bump and a production boot failure: sqlx refuses to start when a
/// recorded checksum disagrees with the one it computes now
/// (`MigrateError::VersionMismatch`). `migration_checksums_match_file_digests`
/// pins every one of them to a digest computed outside sqlx entirely.
fn migrator() -> Migrator {
    Migrator {
        migrations: Cow::Owned(vec![
            Migration::new(
                1,
                Cow::Borrowed("b0 schema"),
                MigrationType::Simple,
                SqlStr::from_static(include_str!("../migrations/0001_b0_schema.sql")),
                false,
            ),
            Migration::new(
                2,
                Cow::Borrowed("billing and web"),
                MigrationType::Simple,
                SqlStr::from_static(include_str!("../migrations/0002_billing_and_web.sql")),
                false,
            ),
            Migration::new(
                3,
                Cow::Borrowed("balance nonnegative"),
                MigrationType::Simple,
                SqlStr::from_static(include_str!("../migrations/0003_balance_nonnegative.sql")),
                false,
            ),
            Migration::new(
                4,
                Cow::Borrowed("estimate and select substrate"),
                MigrationType::Simple,
                SqlStr::from_static(include_str!(
                    "../migrations/0004_estimate_and_select_substrate.sql"
                )),
                false,
            ),
            Migration::new(
                5,
                Cow::Borrowed("stripe checkout intents"),
                MigrationType::Simple,
                SqlStr::from_static(include_str!(
                    "../migrations/0005_stripe_checkout_intents.sql"
                )),
                false,
            ),
            Migration::new(
                6,
                Cow::Borrowed("settlement outbox"),
                MigrationType::Simple,
                SqlStr::from_static(include_str!("../migrations/0006_settlement_outbox.sql")),
                false,
            ),
            Migration::new(
                7,
                Cow::Borrowed("ledger honesty"),
                MigrationType::Simple,
                SqlStr::from_static(include_str!("../migrations/0007_ledger_honesty.sql")),
                false,
            ),
            Migration::new(
                8,
                Cow::Borrowed("autopay"),
                MigrationType::Simple,
                SqlStr::from_static(include_str!("../migrations/0008_autopay.sql")),
                false,
            ),
            Migration::new(
                9,
                Cow::Borrowed("dispute freeze"),
                MigrationType::Simple,
                SqlStr::from_static(include_str!("../migrations/0009_dispute_freeze.sql")),
                false,
            ),
            // 10-12 are reserved for concurrent branches; see the 0013 header.
            // `ignore_missing: false` below rejects an APPLIED migration that
            // has vanished from this list, not a lower-numbered one that
            // arrives late, so a 0010 landing after 0013 has run still applies.
            Migration::new(
                13,
                Cow::Borrowed("dispute resolution"),
                MigrationType::Simple,
                SqlStr::from_static(include_str!("../migrations/0013_dispute_resolution.sql")),
                false,
            ),
            Migration::new(
                14,
                Cow::Borrowed("dispatched reservations"),
                MigrationType::Simple,
                SqlStr::from_static(include_str!(
                    "../migrations/0014_dispatched_reservations.sql"
                )),
                false,
            ),
            Migration::new(
                15,
                Cow::Borrowed("released reservations"),
                MigrationType::Simple,
                SqlStr::from_static(include_str!("../migrations/0015_released_reservations.sql")),
                false,
            ),
            Migration::new(
                16,
                Cow::Borrowed("deposit fee"),
                MigrationType::Simple,
                SqlStr::from_static(include_str!("../migrations/0016_deposit_fee.sql")),
                false,
            ),
            Migration::new(
                17,
                Cow::Borrowed("stripe observed reversals"),
                MigrationType::Simple,
                SqlStr::from_static(include_str!(
                    "../migrations/0017_stripe_observed_reversals.sql"
                )),
                false,
            ),
            Migration::new(
                18,
                Cow::Borrowed("autopay withheld state"),
                MigrationType::Simple,
                SqlStr::from_static(include_str!("../migrations/0018_autopay_withheld.sql")),
                false,
            ),
            Migration::new(
                19,
                Cow::Borrowed("monthly spend rollup"),
                MigrationType::Simple,
                SqlStr::from_static(include_str!("../migrations/0019_monthly_spend_rollup.sql")),
                false,
            ),
            Migration::new(
                20,
                Cow::Borrowed("usage gap and real finish reason"),
                MigrationType::Simple,
                SqlStr::from_static(include_str!(
                    "../migrations/0020_usage_gap_and_real_finish_reason.sql"
                )),
                false,
            ),
            Migration::new(
                21,
                Cow::Borrowed("autopay tax"),
                MigrationType::Simple,
                SqlStr::from_static(include_str!("../migrations/0021_autopay_tax.sql")),
                false,
            ),
            Migration::new(
                22,
                Cow::Borrowed("checkout intent cleanup"),
                MigrationType::Simple,
                SqlStr::from_static(include_str!(
                    "../migrations/0022_checkout_intent_cleanup.sql"
                )),
                false,
            ),
            Migration::new(
                23,
                Cow::Borrowed("key expiry and credit limits"),
                MigrationType::Simple,
                SqlStr::from_static(include_str!(
                    "../migrations/0023_key_expiry_and_credit_limits.sql"
                )),
                false,
            ),
            Migration::new(
                24,
                Cow::Borrowed("autopay tax lifecycle"),
                MigrationType::Simple,
                SqlStr::from_static(include_str!("../migrations/0024_autopay_tax_lifecycle.sql")),
                false,
            ),
            Migration::new(
                25,
                Cow::Borrowed("redemption tax"),
                MigrationType::Simple,
                SqlStr::from_static(include_str!("../migrations/0025_redemption_tax.sql")),
                false,
            ),
            Migration::new(
                26,
                Cow::Borrowed("byok provider keys"),
                MigrationType::Simple,
                SqlStr::from_static(include_str!("../migrations/0026_byok_provider_keys.sql")),
                false,
            ),
            Migration::new(
                27,
                Cow::Borrowed("byok monthly allowance"),
                MigrationType::Simple,
                SqlStr::from_static(include_str!(
                    "../migrations/0027_byok_monthly_allowance.sql"
                )),
                false,
            ),
            Migration::new(
                28,
                Cow::Borrowed("byok fallback opt in"),
                MigrationType::Simple,
                SqlStr::from_static(include_str!("../migrations/0028_byok_fallback_opt_in.sql")),
                false,
            ),
            Migration::new(
                29,
                Cow::Borrowed("cache write tokens"),
                MigrationType::Simple,
                SqlStr::from_static(include_str!("../migrations/0029_cache_write_tokens.sql")),
                false,
            ),
            Migration::new(
                30,
                Cow::Borrowed("key retention policy"),
                MigrationType::Simple,
                SqlStr::from_static(include_str!("../migrations/0030_key_retention_policy.sql")),
                false,
            ),
            Migration::new(
                31,
                Cow::Borrowed("signup source"),
                MigrationType::Simple,
                SqlStr::from_static(include_str!("../migrations/0031_signup_source.sql")),
                false,
            ),
        ]),
        ignore_missing: false,
        locking: true,
        no_tx: false,
        // Both fields are new in sqlx 0.9 and are spelled out at their
        // documented defaults rather than left to `Migrator::DEFAULT`, because
        // each is a way this bump could silently break an existing database
        // and the safe value should be visible at the call site.
        //
        // `table_name` is the bookkeeping table sqlx reads to decide what has
        // already run. 0.8 hardcoded `_sqlx_migrations` into every statement it
        // issued (`sqlx-postgres-0.8.6/src/migrate.rs`); 0.9 made it a field,
        // and its own docs warn that changing it on a live database re-runs
        // every migration. This is that exact literal, so the rows already in
        // production are the rows 0.9 reads.
        table_name: Cow::Borrowed("_sqlx_migrations"),
        // Empty means "create no schemas", which is what 0.8 did — it had no
        // such concept. The router's migrations live in `public` and the
        // deploying role does not need CREATE on the database.
        create_schemas: Cow::Borrowed(&[]),
    }
}

pub async fn migrate(pool: &PgPool) -> Result<()> {
    migrator()
        .run(pool)
        .await
        .context("database migration failed")
}

/// Which metering lane an admission is for (edge mode, stage 3:
/// `docs/design/edge-mode-local-rung.md`).
///
/// The lane is decided in `api::chat_completions`, from server-side
/// configuration alone, BEFORE admission runs — see `api::free_lane_admissible`
/// for the predicate and why it is what it is. This enum only carries that
/// verdict into the admission it changes.
///
/// # What the free lane keeps
///
/// Every GATE, unchanged and in the same order: the presenting key's liveness,
/// the account freeze, both spend ceilings, both velocity ceilings, and the
/// prepaid-credit check when `require_credits` is on. A free lane that skipped
/// rate limiting would be an unmetered, unthrottled inference endpoint behind
/// an API key — a denial-of-service invitation aimed at the operator's own
/// hardware — so the token-denominated velocity cap in particular stays
/// binding. It is the abuse control, and $0 does not make abuse free.
///
/// # What the free lane drops, and what that costs
///
/// The per-user `pg_advisory_xact_lock`, the expiry sweep, the learned sizing
/// choice, and the `usage_reservations` INSERT. Dropping the lock is the point
/// of the stage — it is the serialization that makes one user's concurrent
/// requests queue behind each other — and it has a real, bounded cost: the
/// gates above are evaluated against a snapshot that a concurrent sibling can
/// invalidate, so k simultaneous free requests can each pass a velocity check
/// that their sum would fail. Two properties bound it. Nothing is encumbered,
/// so no race can overdraw a balance or lose money; and the usage the cap reads
/// is append-only, so the overshoot is one in-flight batch and the next
/// minute's window sees every token of every row that landed.
///
/// "That landed" is doing real work in that sentence, and it is the second
/// slippage rather than a restatement of the first: this lane's usage row is
/// written off-path and warn-and-drop
/// ([`UsageSession::observe_free_usage`]), so a row lost to a database blip or
/// to the process dying is inference that was delivered and will never count
/// against anyone's cap. So the honest claim is narrower than "exact in
/// aggregate": approximate at the boundary, exact over the rows that landed.
/// Both slippages cost the operator throughput rather than money, which is why
/// they are acceptable here and would not be for a moment on the metered lane.
///
/// Sizing is always the full requested ceiling on the free lane. The learned
/// sizing exists to encumber less of a customer's balance, there is nothing to
/// encumber, and the concurrency gate that makes learned sizing safe is only
/// trustworthy under the lock this lane does not take — so offering it here
/// would trade a benefit that does not apply for a guarantee that does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MeteringLane {
    /// Take the lock, reserve, and settle: every request that is or may become
    /// a charge. The permanent default and the only lane a priced route may
    /// take.
    Reserved,
    /// Gate, then dispatch: a route the metered path would provably settle at
    /// exactly zero.
    Free,
}

pub async fn begin_usage_session(
    pool: &PgPool,
    key: &AuthenticatedKey,
    sizing: ReservationSizing,
    byok: ByokReservation,
    task_signature: TaskSignature,
    require_credits: bool,
    lane: MeteringLane,
) -> Result<UsageAdmission, sqlx::Error> {
    // No learned sizing off the lock. Forced here rather than trusted from the
    // caller so the invariant holds against every call site there will ever be.
    let sizing = match lane {
        MeteringLane::Reserved => sizing,
        MeteringLane::Free => ReservationSizing::cold(sizing.full),
    };
    for size in [Some(sizing.full), sizing.learned].into_iter().flatten() {
        if size.total_tokens < 0 || size.output_tokens < 0 || size.cost_usd < Decimal::ZERO {
            return Err(sqlx::Error::Protocol(
                "usage reservation cannot be negative".to_owned(),
            ));
        }
    }

    let mut transaction = pool.begin().await?;
    sqlx::query("SET LOCAL lock_timeout = '5s'")
        .execute(&mut *transaction)
        .await?;
    // Serialize admission per USER (not per key) so concurrent requests
    // across a user's keys observe each other's reservations and cannot
    // jointly overdraw the prepaid balance.
    //
    // Not taken on the free lane, which creates no reservation and so has no
    // encumbrance for a sibling to observe and nothing to overdraw. See
    // [`MeteringLane`] for what that costs the gates below and why the cost is
    // bounded. Lock ordering is unaffected: this lane takes only the api_keys
    // row lock, exactly like the two revocation paths, so it can no more
    // deadlock than they can.
    if lane == MeteringLane::Reserved {
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::TEXT, 0))")
            .bind(key.user_id.to_string())
            .execute(&mut *transaction)
            .await?;
    }

    // The presenting key's liveness and both ceilings, atomically, in one round
    // trip. `spend_cap_usd` / `velocity_cap_tokens_per_min` are the presenting
    // key's own caps; the two derived columns are the USER ceiling (see
    // [`UsageAdmission`] on why a user ceiling exists and why it is derived
    // rather than configured, and on why it is the MAX and not the sum). The
    // presenting key must still be live for admission to proceed, so it is
    // always inside the sibling MAX: the derived ceiling can never fall below
    // the presenting key's own cap, and a single-key user's admission is
    // bit-for-bit the pre-change one.
    //
    // # Why this is an UPDATE and not a SELECT
    //
    // Not for `last_used_at` — that ride-along is incidental. It is an UPDATE
    // because the unlocked `SELECT ... disabled` it replaces could read
    // `disabled = false`, have a revocation commit underneath it, and still
    // admit: the operator got their 204 and the revoked key then dispatched one
    // more inference. `UPDATE ... WHERE NOT disabled` takes the row lock, and
    // under READ COMMITTED Postgres re-evaluates the predicate against the
    // freshly committed row version once any concurrent writer releases it. A
    // revocation that commits first therefore leaves this matching zero rows,
    // and admission refuses.
    //
    // The converse ordering is equally sound: if admission's UPDATE commits
    // first, `disable_key`'s own conditional UPDATE blocks on this row lock and
    // does not return 204 until this transaction is done. So "a successful
    // disable" and "no further dispatch" never overlap in either direction.
    //
    // # How it composes with the rest of admission
    //
    // - The per-user advisory lock above is still taken first, so lock ordering
    //   in this crate is advisory-then-row everywhere. Every portal-side writer
    //   of an `api_keys` row — both revocation paths ([`crate::portal`],
    //   [`crate::admin`]) and the key edit in [`crate::portal::update_key`],
    //   which holds `SELECT ... FOR UPDATE` across its read-modify-write — takes
    //   ONLY the api_keys row lock and never the advisory lock, so there is no
    //   cycle to deadlock on. Anything added there that reaches for the advisory
    //   lock inverts this order and creates one.
    // - `SET LOCAL lock_timeout = '5s'` covers this statement. Waiting behind a
    //   revocation that does not commit surfaces as an `Err`, and every error
    //   path out of this function refuses admission — fail-closed is preserved.
    // - The user-scoped quota reads below are untouched and still run in this
    //   same transaction, now with the presenting key's row locked, so a
    //   revocation cannot land between the liveness check and the reservation.
    //
    // The sibling subqueries are evaluated against the statement snapshot, so a
    // sibling revoked *during* this statement can still widen the derived
    // ceiling by one statement's worth of staleness. That was true of the SELECT
    // this replaces and is not what the fix is about: siblings only relax a
    // ceiling, never authorize the presenting key, which is checked above.
    //
    // Matching `presenting.user_id` against the id the advisory lock was taken
    // on makes the lock's scope and the statement's scope provably the same set
    // of rows; a stale [`AuthenticatedKey`] whose cached owner disagrees with
    // the row matches nothing and is rejected.
    //
    // # Expiry (migration 0023) is a predicate here, not a check below
    //
    // `expires_at` joins `NOT disabled` in the WHERE clause rather than riding
    // out in RETURNING to be compared in Rust, and that placement is the whole
    // design:
    //
    // - It costs NOTHING. No extra statement, no extra round trip, no extra
    //   column fetched — one more term in a predicate this statement was
    //   already evaluating against a row it was already locking. This is the
    //   hot path; every inference request pays for whatever is added here.
    // - An expired key falls out of `fetch_optional` as `None`, which is the
    //   same `None` an absent, someone-else's, or revoked key produces, and
    //   the arm below answers all four with `Unauthorized`. A caller cannot
    //   learn from the refusal whether the key never existed, was revoked, or
    //   merely lapsed — the refusal is not an oracle, and expiry does not make
    //   it one.
    // - `NOW()` is transaction-stable, so expiry is evaluated against the same
    //   instant as every other gate in this transaction rather than against a
    //   clock that could tick between them.
    //
    // `expires_at IS NULL` is "never expires" and is what every key predating
    // 0023 carries, so the added term is a tautology for all of them.
    let key_state =
        sqlx::query_as::<_, (Decimal, i32, Decimal, i32, Option<Decimal>, Option<String>)>(
            r#"
        UPDATE api_keys AS presenting
        SET last_used_at = NOW()
        WHERE presenting.id = $1
          AND presenting.user_id = $2
          AND NOT presenting.disabled
          AND (presenting.expires_at IS NULL OR presenting.expires_at > NOW())
        RETURNING
            presenting.spend_cap_usd,
            presenting.velocity_cap_tokens_per_min,
            COALESCE((
                SELECT MAX(sibling.spend_cap_usd)
                FROM api_keys AS sibling
                WHERE sibling.user_id = $2 AND NOT sibling.disabled
            ), presenting.spend_cap_usd) AS user_spend_cap_usd,
            COALESCE((
                SELECT MAX(sibling.velocity_cap_tokens_per_min)
                FROM api_keys AS sibling
                WHERE sibling.user_id = $2 AND NOT sibling.disabled
            ), presenting.velocity_cap_tokens_per_min) AS user_velocity_cap,
            presenting.credit_limit_usd,
            presenting.credit_limit_window
        "#,
        )
        .bind(key.id)
        .bind(key.user_id)
        .fetch_optional(&mut *transaction)
        .await?;
    // Absent, owned by someone else, revoked, or expired: one answer for all
    // four, so admission never becomes an oracle over another user's key ids.
    let Some((
        spend_cap_usd,
        velocity_cap_tokens_per_min,
        user_spend_cap_usd,
        user_velocity_cap_tokens_per_min,
        credit_limit_usd,
        credit_limit_window,
    )) = key_state
    else {
        transaction.rollback().await?;
        return Ok(UsageAdmission::Unauthorized);
    };
    // The column is CHECK-constrained to the three keywords and to being NULL
    // whenever `credit_limit_usd` is (migration 0023), so an unparseable word
    // is unreachable through any writer the schema permits. Refuse rather than
    // silently widen if one appears anyway: a key whose cadence cannot be read
    // has a limit that cannot be enforced, and admitting it would enforce
    // nothing at all.
    let credit_limit_window = match credit_limit_window.as_deref() {
        None => None,
        Some(keyword) => match CreditLimitWindow::from_keyword(keyword) {
            Some(window) => Some(window),
            None => {
                transaction.rollback().await?;
                return Err(sqlx::Error::Protocol(format!(
                    "api key {} carries an unknown credit_limit_window {keyword:?}",
                    key.id
                )));
            }
        },
    };

    // The freeze gate (migration 0009). It sits HERE — inside the admission
    // transaction, under the same per-user advisory lock as every other
    // ceiling, and before a reservation exists — because a freeze that is
    // checked later is a freeze that arrives after ZeroRouter has already paid
    // an upstream for tokens it cannot bill. A chargeback means the money for
    // this account went back to the card; nothing more may be spent on its
    // behalf until an operator says so.
    //
    // Independent of `require_credits`: a frozen account is refused even in a
    // cap-only deployment, because the freeze is about the account, not about
    // the balance. It is also independent of the balance's SIGN — the reversal
    // deliberately leaves a spent-through account negative, and the freeze,
    // not the arithmetic, is what refuses it.
    let frozen =
        sqlx::query_scalar::<_, Option<DateTime<Utc>>>("SELECT frozen_at FROM users WHERE id = $1")
            .bind(key.user_id)
            .fetch_optional(&mut *transaction)
            .await?;
    match frozen {
        // No user row at all: the key's owner vanished. Same answer as a
        // revoked key, so admission never becomes an oracle.
        None => {
            transaction.rollback().await?;
            return Ok(UsageAdmission::Unauthorized);
        }
        Some(Some(_)) => {
            transaction.rollback().await?;
            return Ok(UsageAdmission::AccountFrozen);
        }
        Some(None) => {}
    }

    // Reclaim expired reservations, but only the ones that prove nothing
    // happened. An expired row falls into exactly one of three classes, and
    // only the first may be deleted:
    //
    //   never dispatched, no intent  -> reclaim. The walk never reached an
    //     upstream, so no inference exists to bill and the encumbrance is
    //     genuinely free to release. This is the original behavior and it is
    //     the only case it was ever right for.
    //
    //   dispatched, holds an intent  -> quarantine. Money the customer already
    //     received and ZeroRouter has not yet recorded; deleting it (which is
    //     what this sweep used to do unconditionally) erases the charge, the
    //     usage event, and every trace that either was owed. Parked for
    //     reconciliation instead, readable through [`quarantined_settlements`]
    //     and replayable by [`recover_owed_settlements`] from its payload.
    //
    //   dispatched, holds NO intent  -> quarantine, never reclaim. The request
    //     WAS sent upstream and the intent write never landed: it failed
    //     permanently, or the process died between the answer and the intent.
    //     Without `dispatched_at` this row is byte-identical to one whose walk
    //     never dispatched, so the sweep reclaimed it and delivered inference
    //     was silently forgiven — no event, no debit, no record that anything
    //     was owed (sol review #3, structural half). There is no payload to
    //     replay, so quarantine here buys visibility, not collection: an
    //     operator sees it with a NULL owed amount and reconciles it against
    //     the provider's own usage records.
    //
    // A quarantined row that carries an INTENT stays VISIBLE to the aggregates
    // below, and that is the point: it represents money the customer received
    // and ZeroRouter has not collected, so it must keep encumbering the
    // balance and the caps until it is settled or written off. (This comment
    // previously claimed the opposite — that surviving rows were invisible to
    // admission "exactly as a deleted one was" — which is precisely the hole:
    // the same balance could fund a second request while the first debt
    // stood.) An intentless dispatched row is NOT made to encumber: its debt
    // has no known size and no way to be collected or released, so freezing a
    // customer's balance against it forever is a policy decision for the repo
    // owner rather than a side effect of recording the fact.
    //
    // A RELEASED row (migration 0015) is a record, not a reservation, and this
    // statement may never take one. Belt and braces: a released row is
    // quarantined by construction, and 0014's evidence CHECK means a
    // quarantined row always carries an intent or a dispatch marker, so no
    // released row can match the predicate below today. The filter is stated
    // anyway, because "the record of a forgiven charge outlives the sweep" is
    // too important to hold only by way of a constraint in another file.
    //
    // Both sweep statements are maintenance rather than gates, and the free
    // lane skips them: it holds no lock, so a reclaim racing another user's
    // admission is exactly the interleaving the lock exists to forbid, and a
    // lane that never creates a reservation has no claim on tidying anyone
    // else's. Skipping costs the arithmetic below nothing — its two aggregates
    // already exclude a reclaimable row by predicate (`expires_at > NOW() OR
    // settlement_intent IS NOT NULL`), so whether the DELETE has run yet
    // changes no cap and no balance. A deployment whose traffic is entirely
    // free therefore never sweeps, and correctly so: it has never reserved.
    if lane == MeteringLane::Reserved {
        sqlx::query(
            r#"
        DELETE FROM usage_reservations
        WHERE expires_at <= NOW()
          AND settlement_intent IS NULL
          AND dispatched_at IS NULL
          AND released_at IS NULL
        "#,
        )
        .execute(&mut *transaction)
        .await?;
        // Both quarantine classes in one statement, so the reason a row was
        // parked travels with the parking. `last_settle_error` is the only
        // free-text column `admin owed-settlements` prints, and an intentless
        // row has no settle error to report, so it carries the explanation
        // instead — COALESCEd, so a genuine settle failure is never
        // overwritten.
        sqlx::query(
            r#"
        UPDATE usage_reservations
        SET quarantined_at = NOW(),
            last_settle_error = CASE
                WHEN settlement_intent IS NULL
                    THEN COALESCE(last_settle_error, $1)
                ELSE last_settle_error
            END
        WHERE expires_at <= NOW()
          AND quarantined_at IS NULL
          AND (settlement_intent IS NOT NULL OR dispatched_at IS NOT NULL)
        "#,
        )
        .bind(DISPATCHED_WITHOUT_INTENT)
        .execute(&mut *transaction)
        .await?;
    }

    // Settled usage, aggregated across EVERY key the user owns (disabled ones
    // included — a disabled key's history is still the user's spend) and, in
    // the same pass, restricted to the presenting key so the per-key ceiling
    // can be checked without a second round trip.
    //
    // # Access path
    //
    // Two ceilings with two different shapes, so they read from two different
    // places — still one statement and one round trip, and still one snapshot,
    // because `NOW()` is transaction-stable and both halves see the same one.
    //
    // SPEND is month-to-date, and reading it from `usage_events` meant scanning
    // every row the user had produced this month, on EVERY request and on BOTH
    // lanes. Measured on 523k events with a 20-key user, p50 by that user's
    // month-to-date row count: 0 -> 0.50 ms, 1k -> 0.70 ms, 10k -> 5.26 ms,
    // 30k -> 14.69 ms. That is ~0.47 us/row of pure admission latency that
    // grows all month and resets on the 1st: a customer's own history is what
    // makes their next request slow. It now reads `usage_key_month_spend`
    // (migration 0019), a per-(key, month) running total accrued by trigger as
    // events are inserted, so the read is one index probe per key the user
    // owns rather than one row per request they have made. Same measurement:
    // 0.27 / 0.28 / 0.27 / 0.26 ms — flat, and 57x faster at 30k rows.
    //
    // An earlier note here proposed widening 0001's index to
    // INCLUDE (cost_usd, input_tokens, output_tokens) for an index-only scan
    // instead. That was measured and rejected on two counts. As written it does
    // not even produce an index-only scan — the aggregate also reads
    // `cached_input_tokens`, which the list omits, so the plan stays a bitmap
    // heap scan touching 24,854 heap blocks. Corrected to cover all four
    // payload columns it does reach `Heap Fetches: 0` and halves the time
    // (14.69 -> 7.29 ms at 30k), but the cost stays linear in the user's month
    // at ~0.23 us/row, which moves the row count where the problem returns
    // rather than removing it.
    //
    // VELOCITY is a sliding one-minute window, which no monthly bucket can
    // answer and which does not need one: the window is bounded by throughput,
    // not by history, so `usage_events_key_timestamp_idx (api_key_id, ts DESC)`
    // (0001) answers it as a short per-key range scan whose heap fetches are
    // bounded by one minute of that user's traffic. No new index is added for
    // it, deliberately — see 0019 on why claiming an index-only scan over a hot
    // append-only table would have been a plan that quietly degrades back to
    // heap fetches for exactly the busiest users, whose freshest rows are the
    // ones the visibility map has not caught up with yet.
    //
    // # Why the ceilings still bind on exactly the same values
    //
    // `usage_key_month_spend` is keyed by the UTC month of the event's `ts`,
    // and this reads every bucket from the current month UPWARD rather than
    // just the current one. That `>=` is load-bearing: the predicate it
    // replaces was `ts >= <start of this month>`, which counted a row whose ts
    // landed in a later month (two routers with clocks skewed across a month
    // boundary), so dropping it would have narrowed what the cap enforces.
    // Migration 0019 carries the proof that the two select the same set of
    // events for every possible `ts`.
    //
    // # The per-key credit-limit window (migration 0023) reads from here too
    //
    // Two more scalar subqueries on the same cross join, so the key's
    // window-to-date spend arrives in the SAME round trip as everything above
    // and admission still makes exactly the number of database calls it made
    // before 0023. Which counter answers depends on the key's cadence:
    //
    //   monthly  -> `monthly_spend`, ALREADY SELECTED above for the
    //               `spend_cap_usd` gate. Free; no subquery reads for it, and
    //               `$3` is never 'monthly' below.
    //   daily    -> one PK row of `usage_key_day_spend`.
    //   weekly   -> at most seven PK rows of the same table.
    //   none     -> one PK row of `usage_key_total_spend` (the lifetime cap).
    //
    // `$3` is NULL whenever the key has no `credit_limit_usd` at all, which is
    // every key that predates 0023 and every key whose owner never set a
    // budget. Both subqueries then match nothing — `day >= NULL` and
    // `NULL = 'lifetime'` are both NULL, hence not true — and cost a probe
    // apiece against a narrow table rather than a scan.
    //
    // # Why `day >=` selects exactly the window
    //
    // Buckets are whole UTC days (`usage_event_utc_day` returns DATE, so a
    // bucket has no sub-day component to straddle a boundary with), and every
    // window start below is a UTC midnight: today's date for daily, Monday's
    // date for weekly (`date_trunc('week', ...)` truncates to Monday). So
    // `day >= <start>` and `ts >= <start>` select the same events, exactly —
    // there is no partial bucket at either end, and no event settled before a
    // reset can be counted after it. That is the property 0019 had to prove
    // about month truncation and that DATE grain makes true by construction.
    //
    // The window start is computed from `NOW()` in SQL rather than from the
    // router's own clock, so it is the same transaction-stable instant every
    // other gate here is evaluated against; a router whose clock has drifted
    // cannot shift a customer's window relative to the buckets the trigger
    // wrote.
    let (
        user_monthly_spend,
        user_recent_tokens,
        monthly_spend,
        recent_tokens,
        window_day_spend,
        window_total_spend,
        user_monthly_byok_catalog,
    ) = sqlx::query_as::<_, (Decimal, i64, Decimal, i64, Decimal, Decimal, Decimal)>(
        r#"
        SELECT
            COALESCE(spend.user_monthly_spend, 0) AS user_monthly_spend,
            COALESCE(velocity.user_recent_tokens, 0)::BIGINT AS user_recent_tokens,
            COALESCE(spend.monthly_spend, 0) AS monthly_spend,
            COALESCE(velocity.recent_tokens, 0)::BIGINT AS recent_tokens,
            COALESCE(window_day.day_spend, 0) AS window_day_spend,
            COALESCE(window_total.total_spend, 0) AS window_total_spend,
            COALESCE(spend.user_monthly_byok_catalog, 0) AS user_monthly_byok_catalog
        FROM
            (
                SELECT
                    COALESCE(SUM(rollup.spend_usd), 0) AS user_monthly_spend,
                    COALESCE(
                        SUM(rollup.spend_usd) FILTER (
                            WHERE rollup.api_key_id = $2
                        ),
                        0
                    ) AS monthly_spend,
                    -- The monthly BYOK allowance's consumed side (migration
                    -- 0027). Free: this subquery was already aggregating
                    -- exactly the rows it is summed over, so the allowance
                    -- costs admission one more column in a select list rather
                    -- than a table, a join, or a round trip. Per USER and not
                    -- per key — the allowance is the customer's, and a user who
                    -- minted a second key must not get a second $5,000.
                    COALESCE(SUM(rollup.byok_catalog_usd), 0)
                        AS user_monthly_byok_catalog
                FROM usage_key_month_spend AS rollup
                INNER JOIN api_keys ON api_keys.id = rollup.api_key_id
                WHERE api_keys.user_id = $1
                  AND rollup.month >= usage_event_utc_month(NOW())
            ) AS spend,
            (
                SELECT
                    COALESCE(
                        SUM(
                            usage_events.input_tokens::BIGINT
                                - usage_events.cached_input_tokens::BIGINT
                                + usage_events.output_tokens::BIGINT
                        ),
                        0
                    )::BIGINT AS user_recent_tokens,
                    COALESCE(
                        SUM(
                            usage_events.input_tokens::BIGINT
                                - usage_events.cached_input_tokens::BIGINT
                                + usage_events.output_tokens::BIGINT
                        ) FILTER (
                            WHERE usage_events.api_key_id = $2
                        ),
                        0
                    )::BIGINT AS recent_tokens
                FROM usage_events
                INNER JOIN api_keys ON api_keys.id = usage_events.api_key_id
                WHERE api_keys.user_id = $1
                  AND usage_events.ts >= NOW() - INTERVAL '1 minute'
            ) AS velocity,
            (
                SELECT COALESCE(SUM(usage_key_day_spend.spend_usd), 0) AS day_spend
                FROM usage_key_day_spend
                WHERE usage_key_day_spend.api_key_id = $2
                  AND usage_key_day_spend.day >= CASE $3::TEXT
                          WHEN 'daily' THEN usage_event_utc_day(NOW())
                          WHEN 'weekly'
                              THEN (date_trunc('week', NOW() AT TIME ZONE 'UTC'))::DATE
                          ELSE NULL
                      END
            ) AS window_day,
            (
                SELECT COALESCE(SUM(usage_key_total_spend.spend_usd), 0) AS total_spend
                FROM usage_key_total_spend
                WHERE usage_key_total_spend.api_key_id = $2
                  AND $3::TEXT = 'lifetime'
            ) AS window_total
        "#,
    )
    .bind(key.user_id)
    .bind(key.id)
    .bind(credit_limit_usd.map(|_| match credit_limit_window {
        None => "lifetime",
        Some(CreditLimitWindow::Daily) => "daily",
        Some(CreditLimitWindow::Weekly) => "weekly",
        // Answered by `monthly_spend`, which this statement already selects
        // for the operator ceiling. Naming a bucket neither subquery reads
        // keeps both of them matching nothing.
        Some(CreditLimitWindow::Monthly) => "monthly",
    }))
    .fetch_one(&mut *transaction)
    .await?;
    // In-flight reservations, same two scopes. Expired rows were deleted above,
    // and the `expires_at > NOW()` predicate is kept so a row that expires
    // between the two statements is not counted.
    let (
        user_active_reserved_cost,
        user_active_reserved_tokens,
        active_reserved_cost,
        active_reserved_tokens,
        user_live_reservations,
        user_committed_byok_catalog,
    ) = sqlx::query_as::<_, (Decimal, i64, Decimal, i64, i64, Decimal)>(
        r#"
        SELECT
            COALESCE(SUM(usage_reservations.reserved_cost_usd), 0),
            COALESCE(SUM(usage_reservations.reserved_tokens), 0)::BIGINT,
            COALESCE(
                SUM(usage_reservations.reserved_cost_usd) FILTER (
                    WHERE usage_reservations.api_key_id = $2
                ),
                0
            ),
            COALESCE(
                SUM(usage_reservations.reserved_tokens) FILTER (
                    WHERE usage_reservations.api_key_id = $2
                ),
                0
            )::BIGINT,
            -- How many requests this user has in flight right now, for the
            -- learned-sizing concurrency gate below. Counted off the same scan
            -- as the encumbrance sums, so the gate costs no extra round trip,
            -- and restricted to the unexpired arm: a row that outlived its TTL
            -- while still owing is a DEBT, not a concurrent request. It goes
            -- on encumbering the balance through the sum above; it must not
            -- also make every later request of that user reserve full ceiling
            -- forever.
            COUNT(*) FILTER (WHERE usage_reservations.expires_at > NOW())::BIGINT,
            -- Allowance this user has already committed to requests that are
            -- still in flight (migration 0027), read off the same scan as the
            -- encumbrance sums for the same reason the count above is.
            --
            -- It is what stops k simultaneous requests from each observing the
            -- same remaining allowance and each reserving nothing against it.
            -- The whole set is counted, not just the unexpired arm: unlike the
            -- concurrency count above, a reservation that outlived its TTL
            -- while still owing has NOT stopped being a request that may yet
            -- settle as BYOK and consume allowance, so releasing its commitment
            -- early is exactly the double-claim this column exists to prevent.
            -- The `released_at IS NULL` and intent-carrying filters in the WHERE
            -- clause below still apply, which is correct: a row an operator has
            -- resolved will never settle, so it commits nothing.
            COALESCE(SUM(usage_reservations.byok_catalog_basis_usd), 0)
        FROM usage_reservations
        INNER JOIN api_keys ON api_keys.id = usage_reservations.api_key_id
        WHERE api_keys.user_id = $1
          -- A released row (migration 0015) encumbers nothing, in any state.
          -- An operator has resolved it: either it never owed anything
          -- collectable, or the debt was explicitly forgiven under
          -- `--forgive`. Holding a customer's credit against a charge
          -- ZeroRouter has said it will not collect is a freeze with no end
          -- condition. Stated OUTSIDE the two arms below on purpose — a row
          -- quarantined by exhausted settle retries can still be inside its
          -- TTL, so filtering only the intent arm would leave it encumbering
          -- through the live arm until it expired.
          AND usage_reservations.released_at IS NULL
          AND (
              usage_reservations.expires_at > NOW()
              -- A row carrying a settlement intent is money the customer
              -- already received and ZeroRouter has not yet collected. It
              -- must keep encumbering the balance no matter how old it is:
              -- releasing it at expiry let the SAME dollar admit a second
              -- request, and the first one could then never be collected
              -- (sol review). Expiry only frees reservations that owe
              -- nothing — which is exactly what the reclaim sweep deletes.
              OR usage_reservations.settlement_intent IS NOT NULL
          )
        "#,
    )
    .bind(key.user_id)
    .bind(key.id)
    .fetch_one(&mut *transaction)
    .await?;

    // The learned-sizing concurrency gate (sol review #1). The estimator's
    // sizing encumbers as little as a quarter of the ceiling that still goes
    // upstream, which is safe one request at a time and is not safe k at a
    // time — see [`LEARNED_SIZING_CONCURRENCY_LIMIT`] for the arithmetic. A
    // user already running that many live requests gets the full ceiling for
    // this one.
    //
    // # Why the count is race-safe
    //
    // It is read inside the transaction that already holds
    // `pg_advisory_xact_lock` on this user, from the same statement as the
    // encumbrance sums, and it decides a value used by the INSERT that commits
    // with that lock still held. Two simultaneous admissions for one user are
    // therefore strictly ordered by the lock: the first commits its reservation
    // before the second's count runs, so the second cannot fail to see it.
    // Under READ COMMITTED an uncommitted sibling would be invisible to this
    // count — which is exactly what the lock rules out, and the same property
    // the balance check has always depended on.
    //
    // # Why the decision has to be here
    //
    // The caller sizes learned from the estimator cache, outside any
    // transaction, and could not take this lock without restructuring
    // admission around it. Offering both sizings and choosing one under the
    // lock keeps the ordering, the gates, and the INSERT exactly as they were,
    // and adds a branch rather than a round trip.
    let (reserved_tokens, reserved_output_tokens, reserved_cost_usd, estimator_basis) =
        match sizing.learned {
            Some(learned) if user_live_reservations < LEARNED_SIZING_CONCURRENCY_LIMIT => (
                learned.total_tokens,
                learned.output_tokens,
                learned.cost_usd,
                ReservationBasis::Learned,
            ),
            // Not eligible, or eligible but too concurrent. Either way the
            // request still RUNS — this gate sizes, it never refuses — it just
            // encumbers what it may actually be delivered.
            _ => (
                sizing.full.total_tokens,
                sizing.full.output_tokens,
                sizing.full.cost_usd,
                ReservationBasis::Cold,
            ),
        };

    // The monthly BYOK allowance's reservation arm (migration 0027), decided
    // here for the same reason the learned sizing above is: it needs a figure
    // that is only trustworthy under the advisory lock this transaction holds.
    //
    // # Why this sits BEFORE the gates rather than after them
    //
    // Because it changes what this request COSTS, and every gate below is about
    // cost. A request that will be billed nothing has not spent any of the
    // customer's spend cap, has not drawn on their credit limit, and does not
    // need a funded balance — refusing it on any of those grounds would be
    // refusing a free request for lack of money to pay for it, which is the
    // exact friction the allowance exists to remove. The velocity cap is
    // unaffected either way: it is denominated in tokens, and this changes no
    // token count.
    //
    // Being wrong here can only ever have encumbered a customer briefly for a
    // request that turned out to be free; it cannot admit a billable request
    // with nothing held against it, because `reserves_no_byok_fee` requires the
    // route to be one that can only settle at the fee rate.
    let reserved_cost_usd =
        if reserves_no_byok_fee(byok, user_monthly_byok_catalog, user_committed_byok_catalog) {
            Decimal::ZERO
        } else {
            reserved_cost_usd
        };

    // Both ceilings are enforced and the tighter one wins: a request is
    // admitted only if it fits under the presenting key's own cap AND under the
    // user's derived cap. Aggregating across the user's keys is what makes
    // disable-and-remint (and device-grant fan-out) stop multiplying the
    // allowance — the churned keys' usage still counts.
    if !spend_within_cap(
        monthly_spend,
        active_reserved_cost,
        reserved_cost_usd,
        spend_cap_usd,
    ) || !spend_within_cap(
        user_monthly_spend,
        user_active_reserved_cost,
        reserved_cost_usd,
        user_spend_cap_usd,
    ) {
        transaction.rollback().await?;
        return Ok(UsageAdmission::SpendExceeded);
    }

    // The customer's own budget for this key (migration 0023). `None` is
    // unlimited and is what every key predating 0023 carries, so this whole
    // gate is skipped for them and their admission is bit-for-bit the pre-0023
    // one.
    //
    // # Why it is checked HERE and not earlier
    //
    // After the operator ceilings, deliberately. When both bind, the more
    // useful answer is the one the customer CANNOT fix: raising their own limit
    // will not get them past `spend_cap_usd`, so reporting the operator ceiling
    // first sends them somewhere that helps. It also means the existing gates
    // keep their exact precedence and no pre-0023 refusal changes its code.
    //
    // # The same arithmetic as every other ceiling
    //
    // [`spend_within_cap`] with the key's own in-flight encumbrance
    // (`active_reserved_cost`) on the committed side and the worst-case reserve
    // for THIS request as the projection — the identical semantics the
    // `spend_cap_usd` gate above uses, and for the identical reason: what a
    // request may cost is what it must fit under, because settlement can bill
    // up to the reservation.
    //
    // Two honest consequences, both inherited rather than introduced:
    //
    // * A burst can overshoot the limit by the requests already in flight. The
    //   per-user advisory lock bounds it — request N+1 reads N's reservation on
    //   the committed side, so the overshoot is the reserved amount rather than
    //   unbounded — and OpenRouter's own per-key limit behaves the same way.
    //   The FREE lane takes no lock and creates no reservation, but a free-lane
    //   request settles at exactly zero by construction, so it moves no counter
    //   and can overshoot nothing.
    // * A reservation opened just before a window boundary and still live after
    //   it is counted against the NEW window even though it will settle into
    //   the old one. That is the conservative direction — it refuses slightly
    //   early, never admits past the limit — and correcting it would mean
    //   holding a reservation's own window start, which the settle path would
    //   then have to keep true.
    if let Some(credit_limit_usd) = credit_limit_usd {
        // Which counter answers is decided here, from the same cadence the
        // statement above selected the buckets with, so the range read and the
        // value compared can never come from different windows.
        let window_spend = match credit_limit_window {
            None => window_total_spend,
            Some(CreditLimitWindow::Daily | CreditLimitWindow::Weekly) => window_day_spend,
            Some(CreditLimitWindow::Monthly) => monthly_spend,
        };
        if !spend_within_cap(
            window_spend,
            active_reserved_cost,
            reserved_cost_usd,
            credit_limit_usd,
        ) {
            transaction.rollback().await?;
            return Ok(UsageAdmission::KeyCreditLimitExceeded);
        }
    }

    if !velocity_within_cap(
        recent_tokens,
        active_reserved_tokens,
        reserved_tokens,
        i64::from(velocity_cap_tokens_per_min),
    ) || !velocity_within_cap(
        user_recent_tokens,
        user_active_reserved_tokens,
        reserved_tokens,
        i64::from(user_velocity_cap_tokens_per_min),
    ) {
        transaction.rollback().await?;
        return Ok(UsageAdmission::VelocityExceeded);
    }

    if require_credits {
        let balance =
            sqlx::query_scalar::<_, Decimal>("SELECT credit_balance_usd FROM users WHERE id = $1")
                .bind(key.user_id)
                .fetch_optional(&mut *transaction)
                .await?;
        let Some(balance) = balance else {
            transaction.rollback().await?;
            return Ok(UsageAdmission::Unauthorized);
        };
        let active_user_reserved = sqlx::query_scalar::<_, Decimal>(
            r#"
            SELECT COALESCE(SUM(usage_reservations.reserved_cost_usd), 0)
            FROM usage_reservations
            INNER JOIN api_keys ON api_keys.id = usage_reservations.api_key_id
            WHERE api_keys.user_id = $1
              -- The prepaid half of the 0015 release rule as well: a row an
              -- operator has resolved holds none of this customer's credit.
              AND usage_reservations.released_at IS NULL
              AND (
                  usage_reservations.expires_at > NOW()
                  -- The prepaid half of the same rule as the cap aggregate
                  -- above: a row carrying a settlement intent is money the
                  -- customer already received. Releasing it at expiry let
                  -- the SAME balance fund a second request while the first
                  -- debt was still uncollected (sol review).
                  OR usage_reservations.settlement_intent IS NOT NULL
              )
            "#,
        )
        .bind(key.user_id)
        .fetch_one(&mut *transaction)
        .await?;
        if balance - active_user_reserved < reserved_cost_usd {
            transaction.rollback().await?;
            return Ok(UsageAdmission::InsufficientCredits);
        }
    }

    // Narrowed only after every admission gate has run, so this can never
    // displace a cap decision: reserved_tokens is >= reserved_output_tokens for
    // every caller, and the velocity cap is an INTEGER column, so any output
    // bound past the i32 range is rejected by the velocity gate above first.
    let reserved_output_tokens = i32::try_from(reserved_output_tokens).map_err(|_| {
        sqlx::Error::Protocol("reserved output tokens exceed the database integer range".to_owned())
    })?;
    // The request's id on both lanes; on the reserved lane it is also the
    // reservation row's own id (see [`UsageSession::request_id`]).
    let request_id = Uuid::new_v4();
    // The one write that distinguishes the lanes. The free lane commits the
    // same gated transaction with no encumbrance in it: `last_used_at` is
    // stamped, the key's liveness was proved under its row lock, and nothing
    // holds the customer's credit — because nothing is going to spend it.
    let reservation = match lane {
        MeteringLane::Reserved => {
            let reservation_ttl_seconds =
                i64::try_from(RESERVATION_TTL.as_secs()).map_err(|_| {
                    sqlx::Error::Protocol(
                        "usage reservation lifetime exceeds the database range".to_owned(),
                    )
                })?;
            sqlx::query(
                r#"
        INSERT INTO usage_reservations (
            id,
            api_key_id,
            expires_at,
            reserved_tokens,
            reserved_cost_usd,
            byok_catalog_basis_usd
        )
        VALUES ($1, $2, NOW() + ($3 * INTERVAL '1 second'), $4, $5, $6)
        "#,
            )
            .bind(request_id)
            .bind(key.id)
            .bind(reservation_ttl_seconds)
            .bind(reserved_tokens)
            .bind(reserved_cost_usd)
            // Written on EVERY route that could dispatch BYOK, including the
            // ones that just reserved a full fee — the commitment is about what
            // allowance this request may consume when it settles, which is the
            // same whether or not its own reservation was waived. Recording it
            // only on the waived ones would let a fee-reserving request consume
            // allowance that a later request had already been told was free.
            .bind(byok.catalog_basis)
            .execute(&mut *transaction)
            .await?;
            Some(Reservation {
                task_signature,
                reserved_cost_usd,
                estimator_basis,
            })
        }
        MeteringLane::Free => None,
    };
    transaction.commit().await?;

    Ok(UsageAdmission::Allowed(UsageSession {
        pool: pool.clone(),
        request_id,
        api_key_id: key.id,
        user_id: key.user_id,
        require_credits,
        output_bound: reserved_output_tokens,
        reservation,
    }))
}

impl UsageSession {
    /// The id this request answers under, in the wire's own shape.
    ///
    /// One format for both lanes, and deliberately so: `x-request-id` is a
    /// customer-facing identifier that support tickets, client logs, and the
    /// portal's usage table are all keyed by, and a free-lane request that
    /// announced itself differently would be telling the customer which
    /// billing lane served them — a detail that is ours, not theirs, and one
    /// that would make every consumer of this string learn a second shape.
    /// What the id refers to differs (a reservation on one lane, only the
    /// request on the other); what it looks like, and the `usage_events` row it
    /// leads to, does not.
    #[must_use]
    pub fn request_id(&self) -> String {
        format!("chatcmpl-{}", self.request_id.simple())
    }

    /// The output-token bound admission actually reserved against — or, on the
    /// free lane, the request's own requested ceiling.
    ///
    /// Which of the offered sizings won is decided inside admission, under the
    /// per-user lock, so the caller has to read it back rather than assume it.
    /// The caller's own `reservation_usage` — the bound it bills against when
    /// an upstream reports no usage — must be rebuilt from this, or a request
    /// the concurrency gate re-sized would settle its fallback against a
    /// reservation it no longer matches.
    #[must_use]
    pub fn reserved_output_tokens(&self) -> u32 {
        // Non-negative by construction: every offered sizing is validated at
        // the top of `begin_usage_session`.
        self.output_bound.unsigned_abs()
    }

    /// Which sizing admission chose. `Learned` only when the estimator's
    /// sizing survived the concurrency gate; always `Cold` on the free lane,
    /// which is offered no learned sizing at all ([`MeteringLane`]).
    #[must_use]
    pub fn estimator_basis(&self) -> ReservationBasis {
        self.reservation
            .as_ref()
            .map_or(ReservationBasis::Cold, |reservation| {
                reservation.estimator_basis
            })
    }

    /// Record that this request has begun an upstream call.
    ///
    /// This is what lets the expiry sweep tell "the customer received tokens
    /// and the paperwork was lost" apart from "nothing ever happened". Without
    /// it the two are the same row and the sweep reclaims both, forgiving
    /// delivered inference in silence (migration 0010).
    ///
    /// # Why it is fire-and-forget
    ///
    /// The request path may not grow a round trip that can fail a request, and
    /// there is no existing write at dispatch time to piggyback on — admission
    /// committed before the route was built, and the next write is the
    /// settlement intent, which is precisely the write this marker exists to
    /// survive the absence of. So the UPDATE is spawned and never awaited: it
    /// runs concurrently with the upstream call, adds nothing to latency, and
    /// its failure is a WARN rather than a customer-visible error.
    ///
    /// The cost of that choice is stated rather than hidden: the marker is
    /// best effort. A process that dies inside its own marker round trip
    /// leaves an unmarked dispatched row, which the sweep will still reclaim.
    /// The window this closes is the whole upstream call — seconds to the
    /// fifteen-minute budget; the window it leaves open is one statement.
    ///
    /// Idempotent and safe to call more than once: `dispatched_at IS NULL`
    /// keeps the FIRST dispatch's timestamp, and a row already consumed by a
    /// settle simply matches nothing.
    ///
    /// Handed out as a detached [`DispatchMarker`] rather than called on the
    /// session, because both walks reach their dispatch inside a
    /// `tokio::select!` whose other arm moves the session into a settle
    /// terminal. The marker owns everything it needs, so recording a dispatch
    /// never contends with settling one.
    ///
    /// Inert on the free lane. The marker's entire purpose is to stop the
    /// expiry sweep reclaiming a reservation whose inference was delivered; a
    /// lane with no reservation has no row to stamp, nothing for the sweep to
    /// reclaim, and no charge that could be silently forgiven.
    #[must_use]
    pub fn dispatch_marker(&self) -> DispatchMarker {
        DispatchMarker {
            reservation: self.reservation.as_ref().map(|_| MarkedReservation {
                pool: self.pool.clone(),
                reservation_id: self.request_id,
                api_key_id: self.api_key_id,
            }),
            fired: AtomicBool::new(false),
        }
    }

    /// Settle this request.
    ///
    /// Two durable steps, in this order and never the other way round:
    ///
    /// 1. **Record the intent.** The whole settle payload is written onto the
    ///    reservation row in its own autocommit statement, BEFORE any settle
    ///    transaction runs. Until that commits, the only copy of what the
    ///    customer owes lives in this process's memory; after it, a crash, a
    ///    dropped connection or a rolled-back settle all leave a row that
    ///    [`recover_owed_settlements`] can replay verbatim.
    /// 2. **Settle, retrying transient failures.** [`settle_once`] is
    ///    idempotent — see its documentation for why a retry can neither
    ///    double-debit nor be defeated by a duplicate `request_id` — so the
    ///    only question a retry has to answer is whether the failure was worth
    ///    retrying inside the request at all. A permanent failure returns
    ///    immediately and leaves the durable intent behind instead of burning
    ///    the budget on a settle that cannot start working.
    ///
    /// Takes `&self`. The old signature consumed the session, so the single
    /// settle attempt it ran was also the last one that could ever be made:
    /// any failure after that point returned an error with the payload gone.
    ///
    /// # The free lane never reaches any of it
    ///
    /// A session holding no reservation (edge mode, stage 3) leaves through
    /// [`Self::observe_free_usage`] instead, before the first line of the
    /// settle machinery runs. There is no intent, no settle transaction, no
    /// advisory lock and no debit — not suppressed, but unreachable, because
    /// every one of those steps is expressed in terms of a [`Reservation`]
    /// that does not exist.
    pub async fn record(&self, record: &UsageRecord) -> Result<(), sqlx::Error> {
        self.stamp_byok_use(record);
        let Some(reservation) = &self.reservation else {
            self.observe_free_usage(record);
            return Ok(());
        };
        let intent = SettlementIntent::new(self, reservation, record);
        // The intent is this request's only safety net: the customer may
        // already hold streamed output, and without a stored payload a
        // failed settle leaves nothing to replay — the reservation is later
        // reclaimed as owing nothing and the charge is gone (sol review).
        // A single attempt threw that net away on a blip, so the write is
        // retried on transient errors exactly like the settle it protects.
        let mut backoff = SETTLEMENT_RETRY_BACKOFF;
        for attempt in 1..=SETTLEMENT_ATTEMPTS {
            match self.persist_intent(&intent).await {
                Ok(()) => break,
                Err(error) => {
                    let transient = is_transient(&error);
                    if !transient || attempt == SETTLEMENT_ATTEMPTS {
                        // Reported at the level of a lost charge, because
                        // that is what it may become.
                        tracing::error!(
                            request_id = %self.request_id,
                            attempt,
                            transient,
                            error = %error,
                            "settlement intent could not be persisted; a failed settle for this request would not be recoverable"
                        );
                        break;
                    }
                    tokio::time::sleep(backoff).await;
                    backoff = backoff.saturating_mul(2);
                }
            }
        }
        settle_with_retry(&self.pool, self.request_id, self.api_key_id, &intent).await
    }

    /// Stamp `last_used_at` on the customer's own provider credential, when
    /// this request dispatched on one (migration 0026).
    ///
    /// Fire-and-forget, off the settle path, and on BOTH lanes — the metered
    /// one and the free one — because "this credential served a request" is
    /// true either way. It is a display field on a settings page, so a failure
    /// is warned about and dropped: making a customer's inference depend on a
    /// timestamp write would be an absurd trade, and the settle transaction
    /// below must not grow a reason to abort that has nothing to do with money.
    ///
    /// Keyed on the SERVED row's provider rather than on what the request set
    /// out to use, so a walk that failed over to a house candidate does not
    /// mark the customer's key as having served something it did not.
    fn stamp_byok_use(&self, record: &UsageRecord) {
        if record.telemetry.byok != Some(true) {
            return;
        }
        let pool = self.pool.clone();
        let user_id = self.user_id;
        let provider = record.upstream_provider.clone();
        tokio::spawn(async move {
            if let Err(error) = crate::byok::mark_used(&pool, user_id, &provider).await {
                tracing::warn!(
                    provider = %provider,
                    error = %error,
                    "could not stamp last_used_at on a BYOK credential"
                );
            }
        });
    }

    /// Write the settle payload onto the reservation row that carries it.
    ///
    /// Deliberately outside any transaction: an intent that rolls back
    /// alongside the settle it exists to survive is not an intent. Zero rows
    /// affected means the reservation is already gone; nothing is decided
    /// here, because the settle attempt that follows is what distinguishes
    /// "already settled" (success) from a genuinely lost reservation (error).
    async fn persist_intent(&self, intent: &SettlementIntent) -> Result<(), sqlx::Error> {
        let payload = serde_json::to_string(intent).map_err(|error| {
            sqlx::Error::Protocol(format!("settlement intent is not serializable: {error}"))
        })?;
        sqlx::query(
            r#"
            UPDATE usage_reservations
            SET settlement_intent = $3::JSONB, settlement_intent_at = NOW()
            WHERE id = $1 AND api_key_id = $2
            "#,
        )
        .bind(self.request_id)
        .bind(self.api_key_id)
        .bind(payload)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Record that a free-lane request happened, off the response path (edge
    /// mode, stage 3: *"Token usage is still recorded (asynchronously,
    /// off-path) so hybrid usage stays visible in one dashboard"*).
    ///
    /// # This is observability, and it is only observability
    ///
    /// The design's own security requirement — *"async usage recording must not
    /// become a billing input"* — is met structurally rather than by
    /// convention, because a rule that lives only in a comment is a rule that
    /// a later query will break. The row is written so that every consumer
    /// that could influence money either sees zero or cannot see it at all:
    ///
    /// - **Balance math never reads `usage_events`.** A balance moves through
    ///   `credit_ledger` and `users.credit_balance_usd`, written by
    ///   [`settle_once`] and the purchase paths. This function touches neither,
    ///   so no free row can debit, credit, or clamp anything.
    /// - **Autopay never reads `usage_events` either.**
    ///   [`crate::billing::AUTOPAY_ELIGIBILITY_PREDICATE`] and
    ///   `autopay_candidates` read `users` and `stripe_autopay_intents` only.
    ///   Eligibility for an off-session charge cannot be moved from here.
    /// - **The spend caps sum `cost_usd`,** which is bound to literal zero
    ///   below rather than copied from the record. Adding zero to a sum is the
    ///   strongest form of inert.
    /// - **The estimator cannot see the row at all.** `task_signature`,
    ///   `task_signature_scheme` and `tool_names_sha256` are left NULL, and
    ///   every estimator query is an equality on the signature — so a free row
    ///   matches none of them. That is deliberate and it is the sharpest edge
    ///   here: the segment key omits the model, so a local 8B rung and a cloud
    ///   flagship share a segment, and letting local output lengths train the
    ///   percentiles that SIZE METERED RESERVATIONS would put this lane's
    ///   measurements on the money path by the back door. `estimator_basis` is
    ///   NULL for the same reason and because it is true: no sizing produced
    ///   this row, so the clamp-loss aggregates that key on `'learned'` skip it
    ///   twice over.
    /// - **The velocity cap DOES count it,** through `input_tokens` and
    ///   `output_tokens`, and that is the one deliberate exception. The cap is
    ///   abuse control denominated in tokens, not money; free inference still
    ///   burns the operator's own GPU, and a lane exempt from rate limiting
    ///   would be the cheapest denial-of-service in the product. Counting is
    ///   the safe direction to be wrong in — it can only ever refuse traffic,
    ///   never authorize a charge.
    ///
    /// The free row is identifiable without a schema change, by the two columns
    /// only a reservation can fill: `reserved_cost_usd IS NULL AND
    /// estimator_basis IS NULL` on a row this build wrote. (Rows predating
    /// migration 0004 share that shape, which is why the convention is stated
    /// as "no reservation existed" rather than sold as a marker column.)
    ///
    /// # Why it may be lost, and why that is acceptable
    ///
    /// Spawned and never awaited, exactly like [`DispatchMarker::fire`], for
    /// the same reason: the response path may not grow a round trip that can
    /// fail a request. A failure is a WARN. The metered lane cannot make that
    /// trade — a lost settle is a lost charge, which is why it has a durable
    /// intent and a recovery sweep — but a lost free row costs a line in a
    /// dashboard, and buying it back with a synchronous write would spend the
    /// whole latency win this stage exists for.
    fn observe_free_usage(&self, record: &UsageRecord) {
        if !record.cost_usd.is_zero() {
            // Unreachable by construction — `api::free_lane_admissible`
            // requires the route's SELL rates to be zero, and `cost_usd` is
            // priced from exactly those rates — so reaching it means the skip
            // predicate admitted a priced route and inference has already been
            // given away. Logged at ERROR with the amount, and the row is still
            // written at zero: the charge is gone either way, and a row that
            // lied about the price would only hide it.
            tracing::error!(
                request_id = %self.request_id,
                cost_usd = %record.cost_usd,
                "free-lane request priced above zero; the metering skip admitted a route \
                 that should have reserved and settled"
            );
        }
        let (
            Ok(input_tokens),
            Ok(cached_input_tokens),
            Ok(cache_write_input_tokens),
            Ok(output_tokens),
        ) = (
            checked_token_count(record.usage.prompt_tokens, "prompt_tokens"),
            checked_token_count(record.usage.cached_input_tokens(), "cached_input_tokens"),
            checked_token_count(
                record.usage.cache_write_tokens(),
                "cache_write_input_tokens",
            ),
            checked_token_count(record.usage.completion_tokens, "completion_tokens"),
        )
        else {
            tracing::warn!(
                request_id = %self.request_id,
                "free-lane usage counts exceed the database integer range; no observability row written"
            );
            return;
        };
        let pool = self.pool.clone();
        let request_id = self.request_id;
        let api_key_id = self.api_key_id;
        let telemetry = &record.telemetry;
        let tier = record.tier.clone();
        let upstream_provider = record.upstream_provider.clone();
        let upstream_model = record.upstream_model.clone();
        let candidate_id = telemetry.candidate_id.clone();
        let cost_basis_usd = telemetry.cost_basis(record);
        let sell_rates = rates_snapshot(&telemetry.sell_rates);
        let basis_rates = telemetry.basis_rates.as_ref().map(rates_snapshot);
        let finish_reason = telemetry.finish_reason.clone();
        // Carried from the walk rather than assumed: 'upstream' when a wire
        // reported the provider's own stop reason, 'synthetic' when the router
        // inferred it. Hardcoded 'synthetic' until the wires could tell them
        // apart.
        let finish_reason_source = finish_reason.as_ref().and(telemetry.finish_reason_source);
        let usage_gap = telemetry.usage_gap;
        let attempt_count = i16::try_from(record.attempts.len())
            .ok()
            .filter(|count| *count >= 1);
        let telemetry = telemetry.clone();
        let latency_ms = record.latency_ms;
        let status = record.status;
        tokio::spawn(async move {
            // One statement, but wrapped in a transaction so it can carry a
            // `lock_timeout`, and set to the same 5s every other holder in this
            // crate uses.
            //
            // Since migration 0019 this INSERT fires the accrual trigger, which
            // takes a row lock on the key's `usage_key_month_spend` bucket. That
            // is a lock this path never used to touch, and this lane holds no
            // advisory lock to serialize behind — so a wedged same-key settle
            // sitting on that bucket would otherwise park this task on the lock
            // FOREVER. These tasks are spawned per free request and each holds a
            // pool connection while it waits, so an unbounded wait is not one
            // lost row: it is the pool draining into a stall that reaches the
            // metered lane too. Bounding the wait converts that into the
            // failure this path already accepts.
            //
            // Timing out is therefore the SAME outcome as any other write
            // failure here — a WARN and a missing observability row, never a
            // billing consequence, because nothing on this lane is billable.
            let written = async {
                let mut transaction = pool.begin().await?;
                sqlx::query("SET LOCAL lock_timeout = '5s'")
                    .execute(&mut *transaction)
                    .await?;
                sqlx::query(
                    r#"
                INSERT INTO usage_events (
                    request_id,
                    api_key_id,
                    tier,
                    upstream_provider,
                    upstream_model,
                    input_tokens,
                    cached_input_tokens,
                    output_tokens,
                    cost_usd,
                    latency_ms,
                    status,
                    candidate_id,
                    cost_basis_usd,
                    sell_rates,
                    basis_rates,
                    finish_reason,
                    finish_reason_source,
                    requested_max_tokens,
                    stream,
                    prompt_bytes,
                    message_count,
                    tool_count,
                    attempt_count,
                    shape_ok,
                    priority,
                    usage_gap,
                    byok,
                    cache_write_input_tokens
                )
                VALUES (
                    $1, $2, $3, $4, $5, $6, $7, $8, 0, $9, $10,
                    $11, $12, $13::JSONB, $14::JSONB, $15, $16, $17, $18, $19,
                    $20, $21, $22, $23, $24, $25, $26, $27
                )
                "#,
                )
                .bind(request_id)
                .bind(api_key_id)
                .bind(tier)
                .bind(upstream_provider)
                .bind(upstream_model)
                .bind(input_tokens)
                .bind(cached_input_tokens.min(input_tokens))
                .bind(output_tokens)
                .bind(latency_ms)
                .bind(status)
                .bind(candidate_id)
                .bind(cost_basis_usd)
                .bind(sell_rates)
                .bind(basis_rates)
                .bind(finish_reason)
                .bind(finish_reason_source)
                .bind(telemetry.requested_max_tokens)
                .bind(telemetry.stream)
                .bind(telemetry.prompt_bytes)
                .bind(telemetry.message_count)
                .bind(telemetry.tool_count)
                .bind(attempt_count)
                .bind(telemetry.shape_ok)
                .bind(telemetry.priority.map(Priority::as_str))
                .bind(usage_gap)
                // Recorded on the free lane too, even though the fee arithmetic
                // is moot at a zero sell rate: the row is the only record that
                // this request ran on the customer's credential, and a
                // dashboard counting BYOK traffic must not silently omit the
                // lane that skips metering.
                .bind(telemetry.byok)
                // Clamped into the room the cached count leaves, so the row
                // can never assert three buckets that overflow the prompt.
                .bind(
                    cache_write_input_tokens
                        .min(input_tokens.saturating_sub(cached_input_tokens.min(input_tokens))),
                )
                .execute(&mut *transaction)
                .await?;
                transaction.commit().await
            }
            .await;
            if let Err(error) = written {
                tracing::warn!(
                    request_id = %request_id,
                    error = %error,
                    "free-lane usage row could not be written; this request is invisible to the \
                     dashboard, and nothing about it was billable"
                );
            }
        });
    }
}

/// Records that a reservation's request reached an upstream.
///
/// See [`UsageSession::dispatch_marker`] for why this exists as a detached
/// handle and why the write is fire-and-forget.
///
/// Deliberately not `Clone`: the once-only latch is what keeps a walk that
/// dispatches four times from issuing four statements, and a clone would give
/// each copy its own latch.
#[derive(Debug)]
pub struct DispatchMarker {
    /// The reservation to stamp, or `None` on the free lane — where there is
    /// no reservation, nothing for the expiry sweep to reclaim, and so nothing
    /// this marker could protect. See [`UsageSession::dispatch_marker`].
    reservation: Option<MarkedReservation>,
    fired: AtomicBool,
}

#[derive(Debug)]
struct MarkedReservation {
    pool: PgPool,
    reservation_id: Uuid,
    api_key_id: Uuid,
}

impl DispatchMarker {
    /// Stamp `dispatched_at` without waiting for it.
    ///
    /// Call this at the moment the upstream call begins — not when the walk is
    /// chosen, and not after the answer returns. A walk cancelled before it
    /// dispatched has genuinely delivered nothing and must stay reclaimable.
    ///
    /// Every rung of a walk calls this and only the first one writes. The
    /// column answers "did this request ever reach an upstream", which the
    /// first dispatch settles for good; a later rung's statement could only
    /// match zero rows, and it would still cost a pooled connection at the
    /// exact moment the walk is retrying and the settle is coming.
    pub fn fire(&self) {
        // Checked before the latch so a free-lane marker stays cheap however
        // many times a walk fires it.
        let Some(marked) = &self.reservation else {
            return;
        };
        if self.fired.swap(true, Ordering::Relaxed) {
            return;
        }
        let pool = marked.pool.clone();
        let reservation_id = marked.reservation_id;
        let api_key_id = marked.api_key_id;
        tokio::spawn(async move {
            let marked = sqlx::query(
                r#"
                UPDATE usage_reservations
                SET dispatched_at = NOW()
                WHERE id = $1 AND api_key_id = $2 AND dispatched_at IS NULL
                "#,
            )
            .bind(reservation_id)
            .bind(api_key_id)
            .execute(&pool)
            .await;
            if let Err(error) = marked {
                // Not an error for the customer — the request is unaffected —
                // but it is the loss of the only evidence that would stop this
                // reservation being reclaimed as though it had never run.
                tracing::warn!(
                    request_id = %reservation_id,
                    error = %error,
                    "dispatch marker could not be written; if this request's settlement is also lost, its expired reservation will be reclaimed instead of quarantined"
                );
            }
        });
    }
}

/// Whether a settle transaction did the work or found it already done.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SettleOutcome {
    Settled,
    /// A previous attempt already committed this request's settled row. The
    /// reservation (if one was still lying around) has been reclaimed.
    AlreadySettled,
    /// An operator released this reservation with `--forgive` before the
    /// settle landed. The debt is recorded as given up; charging it now would
    /// contradict a durable operator decision, so nothing is debited and no
    /// settled row is written. Terminal for the caller, like `AlreadySettled`,
    /// but named so logs and operator summaries tell the truth.
    Forgiven,
}

/// Run [`settle_once`] until it succeeds, the failure stops being transient, or
/// the in-request budget runs out.
///
/// Every failure is stamped on the reservation row before it is retried or
/// given up on, so `settle_attempts` and `last_settle_error` describe reality
/// even if this process dies immediately afterwards.
async fn settle_with_retry(
    pool: &PgPool,
    reservation_id: Uuid,
    api_key_id: Uuid,
    intent: &SettlementIntent,
) -> Result<(), sqlx::Error> {
    let mut backoff = SETTLEMENT_RETRY_BACKOFF;
    let mut attempt = 1_u32;
    loop {
        match settle_once(pool, reservation_id, api_key_id, intent).await {
            Ok(SettleOutcome::Settled) => return Ok(()),
            Ok(SettleOutcome::AlreadySettled) => {
                // The ambiguous-COMMIT case resolved in the customer's and
                // ZeroRouter's favour: the money moved exactly once, and this
                // attempt proved it rather than moving it again.
                tracing::warn!(
                    request_id = %reservation_id,
                    attempt,
                    "settlement was already committed by an earlier attempt"
                );
                return Ok(());
            }
            Ok(SettleOutcome::Forgiven) => {
                tracing::warn!(
                    request_id = %reservation_id,
                    attempt,
                    "settlement abandoned: an operator forgave this reservation"
                );
                return Ok(());
            }
            Err(error) => {
                let transient = is_transient(&error);
                let quarantined = record_settle_failure(pool, reservation_id, &error)
                    .await
                    .unwrap_or(None);
                if !transient || attempt >= SETTLEMENT_ATTEMPTS {
                    tracing::error!(
                        request_id = %reservation_id,
                        attempt,
                        transient,
                        quarantined = quarantined.unwrap_or(false),
                        error = %error,
                        "settlement failed; the durable intent is left for recovery"
                    );
                    return Err(error);
                }
                tracing::warn!(
                    request_id = %reservation_id,
                    attempt,
                    error = %error,
                    "settlement failed transiently; retrying"
                );
                tokio::time::sleep(backoff).await;
                backoff = backoff.saturating_mul(3);
                attempt += 1;
            }
        }
    }
}

/// One settle transaction: consume the reservation, append the metering row and
/// its walk ledger, and debit the prepaid balance — or discover that a previous
/// attempt already did all three.
///
/// # Why a retry cannot double-charge
///
/// Exactly-once still comes from `DELETE FROM usage_reservations ... RETURNING`
/// and nothing here weakens it. The debit runs in the same transaction as that
/// DELETE and only when it returned a row, so:
///
/// * if an earlier attempt committed, the reservation row is gone — this
///   attempt's DELETE returns nothing, the balance is never touched, and the
///   presence of the settled `usage_events` row (whose `request_id` migration
///   0001 made UNIQUE) turns the attempt into
///   [`SettleOutcome::AlreadySettled`]. That is what makes an ambiguous COMMIT
///   safe to retry: "did my COMMIT land?" is answered by the database rather
///   than guessed at;
/// * if an earlier attempt rolled back, the reservation row is back and this
///   attempt is the first one to consume it;
/// * two attempts can never both consume it, because the `DELETE` is atomic
///   and both settles serialize on the same per-user advisory lock admission
///   takes.
///
/// A duplicate-key error on the metering INSERT is therefore not a failure to
/// report but a race that has already been decided — the customer has exactly
/// one settled row — so it is reported as success and the orphaned reservation
/// is reclaimed. `credit_ledger_request_unique` (0002) sits underneath all of
/// this as an independent database-level refusal of a second `usage` debit for
/// one request.
async fn settle_once(
    pool: &PgPool,
    reservation_id: Uuid,
    api_key_id: Uuid,
    intent: &SettlementIntent,
) -> Result<SettleOutcome, sqlx::Error> {
    let record = intent.to_record()?;
    let reserved_cost_snapshot = intent.reserved_cost_snapshot()?;
    let input_tokens = checked_token_count(record.usage.prompt_tokens, "prompt_tokens")?;
    let cached_input_tokens =
        checked_token_count(record.usage.cached_input_tokens(), "cached_input_tokens")?;
    let cache_write_input_tokens = checked_token_count(
        record.usage.cache_write_tokens(),
        "cache_write_input_tokens",
    )?;
    let output_tokens = checked_token_count(record.usage.completion_tokens, "completion_tokens")?;

    let mut transaction = pool.begin().await?;
    sqlx::query("SET LOCAL lock_timeout = '5s'")
        .execute(&mut *transaction)
        .await?;
    // Same USER-keyed lock as admission so settlement serializes against
    // concurrent admissions and balance reads for this user.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::TEXT, 0))")
        .bind(intent.user_id.to_string())
        .execute(&mut *transaction)
        .await?;

    // Settle the reservation and recover what admission reserved in the
    // same statement; a missing row means it was already settled or expired.
    // `released_at IS NULL`: a row an operator released with `--forgive` is a
    // debt durably given up. Consuming it here would debit a charge the
    // operator recorded as forgiven — collection must lose to forgiveness no
    // matter which of settle-owed, the recovery sweep, or the request's own
    // late settle gets here.
    let reserved_cost_usd = sqlx::query_scalar::<_, Decimal>(
        "DELETE FROM usage_reservations WHERE id = $1 AND api_key_id = $2 \
         AND released_at IS NULL RETURNING reserved_cost_usd",
    )
    .bind(reservation_id)
    .bind(api_key_id)
    .fetch_optional(&mut *transaction)
    .await?;
    let Some(reserved_cost_usd) = reserved_cost_usd else {
        // Nothing to consume. Three reasons are possible, told apart in order:
        // a surviving released row is a forgiven debt; a settled row means an
        // earlier attempt won; neither means the reservation was lost without
        // ever being billed (an error worth surfacing, and the case the
        // intent-before-settle ordering exists to make impossible).
        let forgiven = sqlx::query_scalar::<_, i32>(
            "SELECT 1 FROM usage_reservations WHERE id = $1 AND released_at IS NOT NULL",
        )
        .bind(reservation_id)
        .fetch_optional(&mut *transaction)
        .await?
        .is_some();
        if forgiven {
            transaction.rollback().await?;
            return Ok(SettleOutcome::Forgiven);
        }
        let already_settled =
            sqlx::query_scalar::<_, i32>("SELECT 1 FROM usage_events WHERE request_id = $1")
                .bind(reservation_id)
                .fetch_optional(&mut *transaction)
                .await?
                .is_some();
        transaction.rollback().await?;
        return if already_settled {
            Ok(SettleOutcome::AlreadySettled)
        } else {
            Err(sqlx::Error::Protocol(
                "usage reservation is missing and no settled row exists for it".to_owned(),
            ))
        };
    };

    // Telemetry derived at settle from the candidate's cost-basis rates and
    // the buffered walk attempts (migration 0004). COGS is priced from the
    // same usage the customer is billed on, so an unmetered row settled at
    // the conservative estimate keeps a comparable basis instead of reading
    // as pure margin.
    let record = &record;
    let telemetry = &record.telemetry;
    let cost_basis_usd = telemetry.cost_basis(record);
    // The monthly BYOK allowance (migration 0027), applied HERE and nowhere
    // else.
    //
    // # Why the fee is priced inside the settle transaction
    //
    // Every other figure on this row was computed by the request path before
    // the intent was written. This one cannot be, and the reason is a race
    // rather than a preference. The allowance is a per-user running total, so
    // pricing against it is a read-then-write, and the read is only trustworthy
    // where nothing else can be writing: two of a user's requests settling at
    // the same moment would each read the same "$10 remaining", each treat $10
    // of their own cost as free, and $10 of allowance would be spent twice.
    //
    // This transaction already holds `pg_advisory_xact_lock` on the user — the
    // same lock admission takes — so the read below and the accrual that
    // follows it are serialized against every other settle for this user. The
    // accrual is not a statement here: it is 0019's AFTER INSERT trigger firing
    // on the `usage_events` INSERT below, inside this same transaction. So the
    // read, the price, and the consumption commit together or not at all, and
    // request N+1 necessarily observes request N's consumption.
    //
    // # The direction this can move a charge
    //
    // Only down. `billable_above_allowance` subtracts before `apply_fee`
    // multiplies, so the recomputed fee is at most the fee the request path
    // already computed, which is what admission sized the reservation against.
    // A settle can therefore come in under what was verified against the
    // balance, never over it, and the `min` below states that as an assertion
    // rather than leaving it as an argument.
    let (cost_usd, byok_catalog_usd) = match record.byok_catalog_usd {
        // A house-credential request. Not eligible for the allowance — the
        // allowance is a discount on ZeroRouter's own routing fee, and a house
        // request is paying the provider's price through ZeroRouter, not a fee
        // on top of a price it paid elsewhere. Its charge is untouched, and so
        // is every line of what this function did before 0027.
        None => (record.cost_usd, None),
        Some(catalog) => {
            // Read from the same rollup and over the same range admission reads
            // (`begin_usage_session`), so "what the customer has consumed" is
            // one definition rather than two that can disagree. The `>=` is
            // 0019's: a row whose ts landed in a later month must still count.
            let consumed = sqlx::query_scalar::<_, Decimal>(
                r#"
                SELECT COALESCE(SUM(rollup.byok_catalog_usd), 0)
                FROM usage_key_month_spend AS rollup
                INNER JOIN api_keys ON api_keys.id = rollup.api_key_id
                WHERE api_keys.user_id = $1
                  AND rollup.month >= usage_event_utc_month(NOW())
                "#,
            )
            .bind(intent.user_id)
            .fetch_one(&mut *transaction)
            .await?;
            let billable = crate::byok::billable_above_allowance(catalog, consumed);
            let fee =
                crate::byok::apply_fee(billable, crate::byok::fee_rate()).ok_or_else(|| {
                    // An overflow is a metering failure, never a wrapped charge —
                    // the rule `apply_fee` exists to enforce. Returning an error
                    // rolls this transaction back, which puts the reservation back
                    // and leaves the durable intent for the recovery sweep.
                    sqlx::Error::Protocol(
                        "BYOK fee overflowed while pricing against the monthly allowance"
                            .to_owned(),
                    )
                })?;
            (fee.min(record.cost_usd), Some(catalog))
        }
    };
    // The losing attempts, summed — and flagged when that sum is only a lower
    // bound. The sum used to be a `filter_map(...).sum()`, which silently
    // dropped every attempt whose COGS was unknown and reported the remainder
    // as if it were the total: three burnt upstream calls of which two were
    // never metered settled as "the attempts cost what the one metered attempt
    // cost". See migration 0007 on why a partial sum must never present as a
    // total.
    let attempts_cogs = AttemptCogs::summarize(&record.attempts);
    // Carried from the walk rather than assumed — see the free-lane sibling.
    let finish_reason_source = telemetry
        .finish_reason
        .as_ref()
        .and(telemetry.finish_reason_source);
    let attempt_count = if record.attempts.is_empty() {
        None
    } else {
        Some(i16::try_from(record.attempts.len()).unwrap_or(i16::MAX))
    };
    let sell_rates_json = rates_snapshot(&telemetry.sell_rates);
    let basis_rates_json = telemetry.basis_rates.as_ref().map(rates_snapshot);

    let settled = sqlx::query(
        r#"
            INSERT INTO usage_events (
                request_id,
                api_key_id,
                tier,
                upstream_provider,
                upstream_model,
                input_tokens,
                cached_input_tokens,
                output_tokens,
                cost_usd,
                latency_ms,
                status,
                candidate_id,
                cost_basis_usd,
                attempts_cost_basis_usd,
                sell_rates,
                basis_rates,
                finish_reason,
                finish_reason_source,
                requested_max_tokens,
                stream,
                prompt_bytes,
                message_count,
                tool_count,
                task_signature,
                attempt_count,
                shape_ok,
                reserved_output_tokens,
                reserved_cost_usd,
                estimator_basis,
                attempts_cost_basis_complete,
                task_signature_scheme,
                tool_names_sha256,
                priority,
                usage_gap,
                byok,
                byok_catalog_usd,
                cache_write_input_tokens
            )
            VALUES (
                $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11,
                $12, $13, $14, $15::JSONB, $16::JSONB, $17, $18, $19, $20, $21,
                $22, $23, $24, $25, $26, $27, $28, $29, $30, $31, $32, $33, $34,
                $35, $36, $37
            )
            "#,
    )
    .bind(reservation_id)
    .bind(api_key_id)
    .bind(&record.tier)
    .bind(&record.upstream_provider)
    .bind(&record.upstream_model)
    .bind(input_tokens)
    .bind(cached_input_tokens.min(input_tokens))
    .bind(output_tokens)
    // The allowance-adjusted charge, not the pre-allowance ceiling the request
    // path computed. `usage_events.cost_usd` is what the customer was billed,
    // so it has to be the number the debit below moves.
    .bind(cost_usd)
    .bind(record.latency_ms)
    .bind(record.status)
    .bind(telemetry.candidate_id.as_deref())
    .bind(cost_basis_usd)
    .bind(attempts_cogs.total)
    .bind(sell_rates_json)
    .bind(basis_rates_json)
    .bind(telemetry.finish_reason.as_deref())
    .bind(finish_reason_source)
    .bind(telemetry.requested_max_tokens)
    .bind(telemetry.stream)
    .bind(telemetry.prompt_bytes)
    .bind(telemetry.message_count)
    .bind(telemetry.tool_count)
    .bind(&intent.task_signature)
    .bind(attempt_count)
    .bind(telemetry.shape_ok)
    .bind(intent.reserved_output_tokens)
    .bind(reserved_cost_snapshot)
    .bind(ReservationBasis::from_keyword(&intent.estimator_basis).as_str())
    .bind(attempts_cogs.complete)
    // Both NULL when replaying an intent persisted before migration 0007:
    // the payload predates the fields, and NULL is exactly "scheme 1, tool
    // digest not captured" (migration 0007). Guessing the current scheme for
    // a key this build did not compute would mislabel the segment.
    .bind(intent.task_signature_scheme)
    .bind(intent.tool_names_sha256.as_deref())
    .bind(telemetry.priority.map(Priority::as_str))
    .bind(telemetry.usage_gap)
    .bind(telemetry.byok)
    // The basis the allowance was consumed in, and the value 0019's accrual
    // trigger folds into `usage_key_month_spend.byok_catalog_usd` as this row
    // lands. Writing it is what makes the next request's allowance read
    // correct, so it is not telemetry — it is the other half of the charge.
    .bind(byok_catalog_usd)
    // Clamped into what the cached count leaves, matching the same clamp on
    // `cached_input_tokens` above: the three prompt buckets are disjoint and
    // must sum to at most `input_tokens`, or the row cannot be read back as an
    // explanation of its own `cost_usd`.
    .bind(
        cache_write_input_tokens
            .min(input_tokens.saturating_sub(cached_input_tokens.min(input_tokens))),
    )
    .execute(&mut *transaction)
    .await;
    if let Err(error) = settled {
        if !is_unique_violation(&error) {
            return Err(error);
        }
        // The settled row for this request already exists, so the customer has
        // been billed exactly once and this attempt must not bill again. The
        // rollback puts the reservation back (it is the same transaction that
        // just consumed it), and reclaiming it is guarded on the settled row
        // actually being there.
        transaction.rollback().await?;
        discard_settled_reservation(pool, reservation_id, api_key_id).await?;
        return Ok(SettleOutcome::AlreadySettled);
    }

    // Attempts ride the settle transaction, inserted AFTER the event row so
    // the FK to the UNIQUE usage_events.request_id holds; exactly-once is
    // inherited from the reservation DELETE...RETURNING above.
    for attempt in &record.attempts {
        // Each dimension is bound independently: an unknown one is SQL NULL,
        // never 0. An attempt priced from the per-chunk output floor knows
        // nothing about the prompt it consumed, and writing 0 there would state
        // that a dispatched upstream call read no prompt.
        let attempt_input = attempt
            .tokens
            .input
            .map(|tokens| checked_token_count(tokens, "attempt_input_tokens"))
            .transpose()?;
        let attempt_cached = attempt
            .tokens
            .cached_input
            .map(|tokens| checked_token_count(tokens, "attempt_cached_input_tokens"))
            .transpose()?
            .map(|cached| cached.min(attempt_input.unwrap_or(cached)));
        // Clamped into the room the cached count leaves, mirroring the clamp
        // on `attempt_cached` above and the one the settled row applies.
        let attempt_cache_write = attempt
            .tokens
            .cache_write_input
            .map(|tokens| checked_token_count(tokens, "attempt_cache_write_input_tokens"))
            .transpose()?
            .map(|written| {
                written.min(
                    attempt_input
                        .unwrap_or(written)
                        .saturating_sub(attempt_cached.unwrap_or(0)),
                )
            });
        let attempt_output = attempt
            .tokens
            .output
            .map(|tokens| checked_token_count(tokens, "attempt_output_tokens"))
            .transpose()?;
        sqlx::query(
            r#"
                INSERT INTO request_attempts (
                    request_id,
                    api_key_id,
                    user_id,
                    ts,
                    attempt_no,
                    candidate_id,
                    upstream_provider,
                    upstream_model,
                    outcome,
                    served,
                    latency_ms,
                    input_tokens,
                    cached_input_tokens,
                    output_tokens,
                    tokens_estimated,
                    cost_basis_usd,
                    finish_reason,
                    validator_kind,
                    cache_write_input_tokens
                )
                VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19)
                "#,
        )
        .bind(reservation_id)
        .bind(api_key_id)
        .bind(intent.user_id)
        .bind(attempt.started_at)
        .bind(attempt.attempt_no)
        .bind(&attempt.candidate_id)
        .bind(&attempt.upstream_provider)
        .bind(&attempt.upstream_model)
        .bind(&attempt.outcome)
        .bind(attempt.served)
        .bind(attempt.latency_ms)
        .bind(attempt_input)
        .bind(attempt_cached)
        .bind(attempt_output)
        .bind(attempt.tokens_estimated)
        .bind(attempt.cost_basis_usd)
        .bind(attempt.finish_reason.as_deref())
        .bind(attempt.validator_kind.as_deref())
        .bind(attempt_cache_write)
        .execute(&mut *transaction)
        .await?;
    }

    // Debit the prepaid balance in the same transaction that settles the
    // reservation; the unique request_id and the settle-exactly-once
    // reservation make the debit idempotent. The debit is clamped to what
    // admission reserved (and thus verified against the balance), so actual
    // usage exceeding the reserved output bound can never overdraw. The
    // balance is only touched when credits gate admission — cap-only
    // deployments record usage_events for metering without moving money.
    // Zero-cost debits write no ledger row (the ledger forbids zero amounts).
    if intent.require_credits {
        // `cost_usd`, not `record.cost_usd`: the allowance has already been
        // applied above, and the balance must move by what the settled row
        // says was charged. Reading the pre-allowance ceiling here would debit
        // a customer for usage the row records as free.
        let debit = cost_usd.min(reserved_cost_usd);
        if debit > Decimal::ZERO {
            let balance_after = sqlx::query_scalar::<_, Decimal>(
                r#"
                    UPDATE users
                    SET credit_balance_usd = credit_balance_usd - $2
                    WHERE id = $1
                    RETURNING credit_balance_usd
                    "#,
            )
            .bind(intent.user_id)
            .bind(debit)
            .fetch_optional(&mut *transaction)
            .await?
            .ok_or_else(|| {
                sqlx::Error::Protocol("usage settlement found no owning user".to_owned())
            })?;
            sqlx::query(
                r#"
                    INSERT INTO credit_ledger (
                        user_id,
                        entry_type,
                        amount_usd,
                        balance_after_usd,
                        request_id
                    )
                    VALUES ($1, 'usage', $2, $3, $4)
                    "#,
            )
            .bind(intent.user_id)
            .bind(-debit)
            .bind(balance_after)
            .bind(reservation_id)
            .execute(&mut *transaction)
            .await?;
        }
    }
    transaction.commit().await?;
    Ok(SettleOutcome::Settled)
}

/// Reclaim a reservation whose request is already settled.
///
/// The `EXISTS` guard is the whole point: this can only ever remove a
/// reservation the ledger proves was settled, so a bug here cannot release an
/// unbilled reservation.
async fn discard_settled_reservation(
    pool: &PgPool,
    reservation_id: Uuid,
    api_key_id: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"
        DELETE FROM usage_reservations
        WHERE id = $1
          AND api_key_id = $2
          AND EXISTS (SELECT 1 FROM usage_events WHERE request_id = $1)
        "#,
    )
    .bind(reservation_id)
    .bind(api_key_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Stamp a failed settle on the reservation row and quarantine it once the
/// budget is spent. Returns whether the row is now quarantined, or `None` when
/// the reservation is already gone.
///
/// Best-effort by nature — it runs precisely when the database is misbehaving —
/// so callers treat its own failure as "unknown" rather than propagating it.
async fn record_settle_failure(
    pool: &PgPool,
    reservation_id: Uuid,
    error: &sqlx::Error,
) -> Result<Option<bool>, sqlx::Error> {
    let detail: String = error.to_string().chars().take(500).collect();
    sqlx::query_scalar::<_, bool>(
        r#"
        UPDATE usage_reservations
        SET settle_attempts = settle_attempts + 1,
            last_settle_error = $2,
            quarantined_at = CASE
                WHEN settlement_intent IS NULL THEN NULL
                WHEN quarantined_at IS NOT NULL THEN quarantined_at
                WHEN settle_attempts + 1 >= $3 THEN NOW()
                ELSE NULL
            END
        WHERE id = $1
        RETURNING quarantined_at IS NOT NULL
        "#,
    )
    .bind(reservation_id)
    .bind(detail)
    .bind(MAX_SETTLE_ATTEMPTS)
    .fetch_optional(pool)
    .await
}

/// Take a reservation out of the automatic path with a stated reason.
async fn quarantine_settlement(
    pool: &PgPool,
    reservation_id: Uuid,
    reason: &str,
) -> Result<(), sqlx::Error> {
    let detail: String = reason.chars().take(500).collect();
    sqlx::query(
        r#"
        UPDATE usage_reservations
        SET quarantined_at = COALESCE(quarantined_at, NOW()),
            last_settle_error = $2
        WHERE id = $1 AND settlement_intent IS NOT NULL
        "#,
    )
    .bind(reservation_id)
    .bind(detail)
    .execute(pool)
    .await?;
    Ok(())
}

/// Whether a settle failure is worth retrying at all.
///
/// Fails closed: anything not positively recognised as transient is treated as
/// permanent, which returns the request immediately and leaves the durable
/// intent for an operator instead of spending the budget on an error that
/// cannot clear. Conversion faults, CHECK violations and trigger rejections all
/// land here, and they should — retrying them only delays the customer.
fn is_transient(error: &sqlx::Error) -> bool {
    match error {
        // The pool could not hand out a connection in time, or the connection
        // died under the statement. Both clear on their own.
        sqlx::Error::PoolTimedOut | sqlx::Error::PoolClosed | sqlx::Error::Io(_) => true,
        // SQLSTATEs that describe a condition of the moment rather than of the
        // statement: serialization_failure / deadlock_detected (40001, 40P01),
        // lock_not_available from the 5s `SET LOCAL lock_timeout` waiting on
        // the per-user advisory lock (55P03), query_canceled and the shutdown
        // family (57014, 57P01-57P03), resource exhaustion (53200, 53300), and
        // the whole class-08 connection-exception family.
        sqlx::Error::Database(database) => database.code().is_some_and(|code| {
            matches!(
                code.as_ref(),
                "40001"
                    | "40P01"
                    | "55P03"
                    | "57014"
                    | "57P01"
                    | "57P02"
                    | "57P03"
                    | "53300"
                    | "53200"
            ) || code.starts_with("08")
        }),
        _ => false,
    }
}

fn is_unique_violation(error: &sqlx::Error) -> bool {
    matches!(error, sqlx::Error::Database(database) if database.is_unique_violation())
}

/// What one [`recover_owed_settlements`] pass did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct SettlementRecovery {
    /// Owed settlements this pass turned into a settled row and a debit.
    pub settled: u64,
    /// Owed settlements whose request turned out to be settled already — the
    /// ambiguous-COMMIT case. The orphaned reservation is now reclaimed.
    pub already_settled: u64,
    /// Owed settlements that failed again and are still queued.
    pub failed: u64,
    /// Owed settlements handed to an operator instead of being retried again.
    pub quarantined: u64,
    /// Rows found released with `--forgive`: nothing was collected, by a
    /// recorded operator decision rather than by failure.
    pub forgiven: u64,
}

/// Replay settlements that were recorded as owed and never committed.
///
/// This is the durable backstop behind the bounded in-request retry: whatever
/// killed the original settle — a crashed process, an outage longer than a
/// request, a connection that died at COMMIT — the payload is still on the
/// reservation row and this replays it through the same [`settle_once`] the
/// request path uses. Because it is the same code and the same stored payload,
/// a recovered settle charges exactly what the original would have charged and
/// can never charge more.
///
/// Only intents older than [`SETTLEMENT_RECOVERY_GRACE`] are considered, so
/// this cannot collide with a request still working through its own retries;
/// and even a collision would be harmless, since both paths serialize on the
/// per-user advisory lock and the loser sees `AlreadySettled`.
/// Collect ONE settlement an operator has inspected, even if it is
/// quarantined.
///
/// Quarantine deliberately ends automatic retry: eight failures means
/// something is wrong that retrying will not fix, and a hot loop against a
/// poisoned row helps nobody. But it left the operator with no way to
/// finish the job — the money is owed, the intent is stored, and nothing
/// could collect it. This is that path, and it is deliberately
/// single-row: an operator reads `admin owed-settlements`, decides about a
/// specific debt, and collects exactly that one. A blunt "settle every
/// parked row" sweep would act on rows nobody looked at.
///
/// The replay is the same idempotent settle every other caller uses, so a
/// row that somehow did settle comes back `AlreadySettled` and moves no
/// balance.
pub async fn recover_quarantined_settlement(
    pool: &PgPool,
    request_id: Uuid,
) -> Result<SettlementRecovery, sqlx::Error> {
    let owed = sqlx::query_as::<_, (Uuid, Uuid, String, Option<DateTime<Utc>>)>(
        r#"
        SELECT id, api_key_id, settlement_intent::TEXT, released_at
        FROM usage_reservations
        WHERE id = $1 AND settlement_intent IS NOT NULL
        "#,
    )
    .bind(request_id)
    .fetch_optional(pool)
    .await?;
    let mut summary = SettlementRecovery::default();
    let Some((reservation_id, api_key_id, payload, released_at)) = owed else {
        return Ok(summary);
    };
    // A released row is a debt an operator durably gave up. Collection loses
    // to forgiveness: report it, never replay it. (settle_once would refuse
    // too — this answers the operator without spending a settle attempt.)
    if let Some(released_at) = released_at {
        tracing::warn!(
            request_id = %reservation_id,
            %released_at,
            "collection refused: this reservation was forgiven by an operator"
        );
        summary.forgiven += 1;
        return Ok(summary);
    }
    let Ok(intent) = serde_json::from_str::<SettlementIntent>(&payload) else {
        summary.failed += 1;
        return Ok(summary);
    };
    if intent.version != SETTLEMENT_INTENT_VERSION {
        summary.failed += 1;
        return Ok(summary);
    }
    match settle_once(pool, reservation_id, api_key_id, &intent).await {
        Ok(SettleOutcome::Settled) => {
            tracing::info!(request_id = %reservation_id, "quarantined settlement collected");
            summary.settled += 1;
        }
        Ok(SettleOutcome::AlreadySettled) => summary.already_settled += 1,
        // Unreachable here by the released-row checks above, but the compiler
        // rightly demands an answer, and the honest one is the counter.
        Ok(SettleOutcome::Forgiven) => summary.forgiven += 1,
        Err(error) => {
            tracing::error!(
                request_id = %reservation_id,
                error = %error,
                "operator collection of a quarantined settlement failed"
            );
            summary.failed += 1;
        }
    }
    Ok(summary)
}

pub async fn recover_owed_settlements(
    pool: &PgPool,
    limit: i64,
) -> Result<SettlementRecovery, sqlx::Error> {
    let grace_seconds = i64::try_from(SETTLEMENT_RECOVERY_GRACE.as_secs()).unwrap_or(i64::MAX);
    let owed = sqlx::query_as::<_, (Uuid, Uuid, String)>(
        r#"
        SELECT id, api_key_id, settlement_intent::TEXT
        FROM usage_reservations
        WHERE settlement_intent IS NOT NULL
          AND quarantined_at IS NULL
          AND settlement_intent_at <= NOW() - ($2 * INTERVAL '1 second')
        ORDER BY settlement_intent_at
        LIMIT $1
        "#,
    )
    .bind(limit.max(0))
    .bind(grace_seconds)
    .fetch_all(pool)
    .await?;

    let mut summary = SettlementRecovery::default();
    for (reservation_id, api_key_id, payload) in owed {
        let intent = match serde_json::from_str::<SettlementIntent>(&payload) {
            Ok(intent) if intent.version == SETTLEMENT_INTENT_VERSION => intent,
            Ok(intent) => {
                // A payload written by a build that knew a different shape.
                // Guessing at it would guess at a charge.
                quarantine_settlement(
                    pool,
                    reservation_id,
                    &format!("unsupported settlement payload version {}", intent.version),
                )
                .await?;
                summary.quarantined += 1;
                continue;
            }
            Err(error) => {
                quarantine_settlement(
                    pool,
                    reservation_id,
                    &format!("settlement payload is unreadable: {error}"),
                )
                .await?;
                summary.quarantined += 1;
                continue;
            }
        };
        match settle_once(pool, reservation_id, api_key_id, &intent).await {
            Ok(SettleOutcome::Settled) => {
                tracing::info!(
                    request_id = %reservation_id,
                    "owed settlement recovered"
                );
                summary.settled += 1;
            }
            Ok(SettleOutcome::AlreadySettled) => summary.already_settled += 1,
            // Unreachable here by the released-row checks above, but the compiler
            // rightly demands an answer, and the honest one is the counter.
            Ok(SettleOutcome::Forgiven) => summary.forgiven += 1,
            Err(error) => {
                let quarantined = record_settle_failure(pool, reservation_id, &error)
                    .await
                    .unwrap_or(None)
                    .unwrap_or(false);
                if quarantined {
                    tracing::error!(
                        request_id = %reservation_id,
                        error = %error,
                        "owed settlement quarantined for reconciliation"
                    );
                    summary.quarantined += 1;
                } else {
                    summary.failed += 1;
                }
            }
        }
    }
    Ok(summary)
}

/// A settlement that could not be recorded automatically and is waiting on an
/// operator. Read by `zerorouter admin owed-settlements`.
#[derive(Clone, Debug, serde::Serialize)]
pub struct QuarantinedSettlement {
    /// Equal to the `usage_events.request_id` this settlement would have
    /// written, so the ledger and the quarantine share one key.
    pub request_id: Uuid,
    pub api_key_id: Uuid,
    pub quarantined_at: DateTime<Utc>,
    pub settle_attempts: i32,
    /// The admission-verified ceiling; the recovered debit can never exceed it.
    pub reserved_cost_usd: Decimal,
    /// What the stored payload says the customer owes, when it is readable.
    pub owed_cost_usd: Option<Decimal>,
    pub last_settle_error: Option<String>,
}

/// Every settlement currently parked for reconciliation, oldest first.
pub async fn quarantined_settlements(
    pool: &PgPool,
    limit: i64,
) -> Result<Vec<QuarantinedSettlement>, sqlx::Error> {
    let rows = sqlx::query_as::<
        _,
        (
            Uuid,
            Uuid,
            DateTime<Utc>,
            i32,
            Decimal,
            Option<Decimal>,
            Option<String>,
        ),
    >(
        r#"
        SELECT
            id,
            api_key_id,
            quarantined_at,
            settle_attempts,
            reserved_cost_usd,
            -- Pattern-guarded so an unreadable payload cannot fail the whole
            -- reconciliation query; the row still has to be listed.
            CASE
                WHEN settlement_intent->>'cost_usd' ~ '^[0-9]+(\.[0-9]+)?$'
                    THEN (settlement_intent->>'cost_usd')::NUMERIC
            END,
            last_settle_error
        FROM usage_reservations
        WHERE quarantined_at IS NOT NULL
          -- A released row (migration 0015) has been resolved by an operator
          -- and is a record, not work. Leaving it here is what turns the
          -- queue into something that only grows, and a queue nobody finishes
          -- reading is where the rows that DO need collecting get lost.
          AND released_at IS NULL
        ORDER BY quarantined_at
        LIMIT $1
        "#,
    )
    .bind(limit.max(0))
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(
                request_id,
                api_key_id,
                quarantined_at,
                settle_attempts,
                reserved_cost_usd,
                owed_cost_usd,
                last_settle_error,
            )| QuarantinedSettlement {
                request_id,
                api_key_id,
                quarantined_at,
                settle_attempts,
                reserved_cost_usd,
                owed_cost_usd,
                last_settle_error,
            },
        )
        .collect())
}

/// What [`release_quarantined_reservation`] did, or why it refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReservationRelease {
    /// The row is resolved: it has left the reconciliation queue and holds
    /// none of the customer's credit. Nothing was debited and nothing was
    /// credited — a release settles a charge that was never taken.
    Released {
        released_at: DateTime<Utc>,
        /// Whether the row carried a settlement intent, i.e. whether this was
        /// a debt given up (`--forgive`) or a row that never had a collectable
        /// amount at all.
        owed: bool,
        /// The charge given up, when the stored payload states a readable one.
        /// `None` for an intentless row (there is no payload) and for a
        /// payload whose amount cannot be read — never zero, which would
        /// claim the release cost nothing.
        forgiven_usd: Option<Decimal>,
    },
    /// This reservation was already released. The idempotent no-op: it writes
    /// nothing and reports the release that stands.
    AlreadyReleased {
        released_at: DateTime<Utc>,
        note: Option<String>,
    },
    /// Not a row this command may act on. Carries the operator-facing reason;
    /// `admin` turns it into a non-zero exit.
    Refused { reason: String },
}

/// Resolve ONE quarantined reservation an operator has inspected: mark it
/// released, with a stated reason, so it leaves the queue for good.
///
/// [`quarantined_settlements`] can hold two classes, and until this existed
/// only one of them had an exit. A row carrying a settlement intent is
/// collectable through [`recover_quarantined_settlement`] — that is the debt
/// being *paid*, and it stays the default. A dispatched row carrying no intent
/// (migration 0014) is a charge that was lost before it was ever written down:
/// the amount is unknowable, there is no payload to replay, and it does not
/// encumber. Nothing could ever act on it, so it accumulated in the operator's
/// queue forever, and a queue that only grows is one that stops being read.
///
/// # What it refuses, and why by name
///
/// - A **live** reservation, or one that is merely expired: neither is
///   quarantined, and a request still in flight is finished by settlement, an
///   expired one by the sweep. Releasing either would be this command reaching
///   around the paths that exist to charge honestly.
/// - An **owed** row without `forgive`: the debt is collectable and the
///   operator is pointed at `settle-owed`. Giving up money must be typed out
///   in full, never reached by taking the shortest path through a menu.
/// - An **already released** row: reported as such and written to twice by
///   nobody. The first release's note is the record, and a second one would
///   overwrite the sentence explaining the decision.
///
/// # It never debits anyone
///
/// No branch here moves a balance. What `forgive` frees is the ENCUMBRANCE the
/// owed row held through admission's aggregates — credit reserved against a
/// charge ZeroRouter has just said it will not collect. The `credit_ledger` is
/// not touched, because an unsettled reservation was never debited: there is
/// no entry to reverse, and a `writeoff` row would double-count against the
/// 0013 bad-debt total.
///
/// # Serialization
///
/// The whole decision runs under the same per-user advisory lock admission,
/// settlement and every credit write take, then `FOR UPDATE` on the row —
/// advisory-then-row, this crate's lock order everywhere. That is what makes
/// the classification the release acts on the same one that was true when it
/// committed, and what orders the encumbrance change against a concurrent
/// admission rather than landing in the middle of one.
pub async fn release_quarantined_reservation(
    pool: &PgPool,
    request_id: Uuid,
    note: &str,
    forgive: bool,
) -> Result<ReservationRelease, sqlx::Error> {
    let note = note.trim();
    if note.is_empty() {
        return Err(sqlx::Error::Protocol(
            "a reservation release must state its reason".to_owned(),
        ));
    }

    // The advisory lock is per USER and the reservation names a KEY, so the
    // owner has to be resolved before the lock can be taken. Nothing is
    // decided on this read: every fact the decision rests on is re-read under
    // the lock below, and a row that disappears in between (settled by its own
    // request, collected by `settle-owed`) is refused as missing.
    let owner = sqlx::query_scalar::<_, Uuid>(
        r#"
        SELECT api_keys.user_id
        FROM usage_reservations
        INNER JOIN api_keys ON api_keys.id = usage_reservations.api_key_id
        WHERE usage_reservations.id = $1
        "#,
    )
    .bind(request_id)
    .fetch_optional(pool)
    .await?;
    let Some(user_id) = owner else {
        return Ok(ReservationRelease::Refused {
            reason: format!(
                "no reservation {request_id} exists; a settled or reclaimed \
                 request leaves no row, a free-lane request never had one, and \
                 only a quarantined one can be released"
            ),
        });
    };

    let mut transaction = pool.begin().await?;
    sqlx::query("SET LOCAL lock_timeout = '5s'")
        .execute(&mut *transaction)
        .await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::TEXT, 0))")
        .bind(user_id.to_string())
        .execute(&mut *transaction)
        .await?;

    #[allow(clippy::type_complexity)]
    let row = sqlx::query_as::<
        _,
        (
            Option<DateTime<Utc>>,
            Option<DateTime<Utc>>,
            Option<String>,
            bool,
            bool,
            Option<Decimal>,
        ),
    >(
        r#"
        SELECT
            quarantined_at,
            released_at,
            released_note,
            -- Compared in SQL, against the same clock the sweep and the
            -- aggregates use, so the answer cannot drift with the caller's.
            expires_at > NOW(),
            settlement_intent IS NOT NULL,
            -- Pattern-guarded exactly as `quarantined_settlements` reads it:
            -- an unreadable payload must not fail the release, it must make
            -- the amount unknown.
            CASE
                WHEN settlement_intent->>'cost_usd' ~ '^[0-9]+(\.[0-9]+)?$'
                    THEN (settlement_intent->>'cost_usd')::NUMERIC
            END
        FROM usage_reservations
        WHERE id = $1
        FOR UPDATE
        "#,
    )
    .bind(request_id)
    .fetch_optional(&mut *transaction)
    .await?;
    let Some((quarantined_at, released_at, released_note, live, owed, owed_cost_usd)) = row else {
        transaction.rollback().await?;
        return Ok(ReservationRelease::Refused {
            reason: format!(
                "no reservation {request_id} exists; a settled or reclaimed \
                 request leaves no row, a free-lane request never had one, and \
                 only a quarantined one can be released"
            ),
        });
    };

    if let Some(released_at) = released_at {
        transaction.rollback().await?;
        return Ok(ReservationRelease::AlreadyReleased {
            released_at,
            note: released_note,
        });
    }
    if quarantined_at.is_none() {
        transaction.rollback().await?;
        return Ok(ReservationRelease::Refused {
            reason: if live {
                format!(
                    "reservation {request_id} is still live; a running request \
                     is finished by settlement, not released"
                )
            } else {
                format!(
                    "reservation {request_id} is expired but not quarantined; \
                     the expiry sweep resolves those, and it has not run on \
                     this one yet"
                )
            },
        });
    }
    if owed && !forgive {
        let amount = owed_cost_usd.map_or_else(
            || "an amount its payload does not state readably".to_owned(),
            |amount| format!("${amount}"),
        );
        transaction.rollback().await?;
        return Ok(ReservationRelease::Refused {
            reason: format!(
                "reservation {request_id} still owes {amount} and its \
                 settlement payload can be replayed; collect it with \
                 `zerorouter admin settle-owed --request-id {request_id}`, or \
                 pass --forgive to give that charge up"
            ),
        });
    }

    // Guarded on `released_at IS NULL` as well as read under the lock: the
    // UPDATE is the one statement that must not be able to overwrite an
    // existing release's note, whatever a future caller does.
    let released_at = sqlx::query_scalar::<_, DateTime<Utc>>(
        r#"
        UPDATE usage_reservations
        SET released_at = NOW(), released_note = $2
        WHERE id = $1 AND released_at IS NULL
        RETURNING released_at
        "#,
    )
    .bind(request_id)
    .bind(note)
    .fetch_one(&mut *transaction)
    .await?;
    transaction.commit().await?;
    tracing::info!(
        request_id = %request_id,
        owed,
        "quarantined reservation released by an operator"
    );
    Ok(ReservationRelease::Released {
        released_at,
        owed,
        forgiven_usd: if owed { owed_cost_usd } else { None },
    })
}

/// The durable settle payload: everything a settle transaction needs, in a form
/// that outlives the process that built it.
///
/// Money is carried as exact decimal STRINGS, never JSON numbers. A JSON number
/// round-trips through a float, and this payload is replayed to move a balance;
/// a string reproduces the `Decimal` exactly and stays readable in `psql`.
/// Everything else here is the same metadata already written to `usage_events`
/// and `request_attempts` — no prompt content — so persisting it changes
/// nothing about what ZeroRouter retains.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct SettlementIntent {
    version: u8,
    user_id: Uuid,
    require_credits: bool,
    task_signature: String,
    /// Signature provenance (migration 0007). `#[serde(default)]` rather than a
    /// payload-version bump: an intent written by a pre-0007 build is still
    /// perfectly replayable, and `None` is the truthful reading of it — scheme
    /// 1, tool digest not captured — where a version bump would quarantine a
    /// recoverable charge over telemetry it does not need.
    #[serde(default)]
    task_signature_scheme: Option<i16>,
    #[serde(default)]
    tool_names_sha256: Option<String>,
    reserved_output_tokens: i32,
    /// The reservation's admission-verified cost ceiling, snapshotted onto the
    /// settled row. The clamp itself still reads the live value returned by the
    /// settle `DELETE ... RETURNING`, never this copy.
    reserved_cost_usd: String,
    /// Which sizing produced the reservation. `#[serde(default)]` to cold:
    /// an intent written by a pre-Stage-4 build was byte-bound by
    /// construction, so cold is the truthful reading, not a guess.
    #[serde(default = "default_estimator_basis")]
    estimator_basis: String,
    tier: String,
    upstream_provider: String,
    upstream_model: String,
    usage: UsagePayload,
    cost_usd: String,
    /// The catalog-equivalent cost of a BYOK request, carried so the settle
    /// transaction can price it against the month's remaining allowance
    /// (migration 0027).
    ///
    /// `#[serde(default)]` on the same contract as `byok` below: an intent
    /// written before the allowance existed has no such field, and `None` is
    /// the truthful reading — that request was priced by #103's flat 5% and
    /// replaying it must reproduce that price, not retroactively grant it an
    /// allowance it was never told about.
    ///
    /// # This is the one field of this payload that CAN re-price a replay
    ///
    /// Every other figure here is replayed verbatim. This one is not: when it
    /// is `Some`, [`settle_once`] recomputes `cost_usd` from it and the
    /// month-to-date accumulator, under the per-user advisory lock. That is not
    /// a weakening of the replay contract but the only place the allowance can
    /// be applied without a race — the accumulator is accrued by a trigger
    /// inside the settle transaction, so reading it anywhere earlier reads a
    /// snapshot a concurrent settle can invalidate, and two requests would both
    /// claim the same last dollar.
    ///
    /// It is safe to replay because the recomputation and the accrual are the
    /// same transaction: a settle that did not commit consumed no allowance, so
    /// the retry recomputes against the same state and reaches the same number.
    /// A retry that lands after OTHER requests have settled prices against the
    /// allowance they left, which is the correct answer — the allowance is
    /// consumed in settle order, and this request settled later.
    ///
    /// The recomputation can only ever REDUCE the charge (the allowance
    /// subtracts before the rate multiplies), so it can never exceed the
    /// reservation admission verified against the balance.
    #[serde(default)]
    byok_catalog_usd: Option<String>,
    latency_ms: i32,
    status: i16,
    telemetry: TelemetryPayload,
    attempts: Vec<AttemptPayload>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
struct UsagePayload {
    prompt_tokens: u64,
    cached_input_tokens: u64,
    /// `#[serde(default)]` for the reason every other late field here carries
    /// one: an intent written before this dimension existed has no such key,
    /// and a settle that cannot replay is a settle that never completes. It
    /// defaults to 0 — "no writes" — which is precisely what such an intent was
    /// priced at when it was written.
    #[serde(default)]
    cache_write_input_tokens: u64,
    completion_tokens: u64,
    total_tokens: u64,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
struct RatesPayload {
    input_per_mtok: Option<f64>,
    cached_input_per_mtok: Option<f64>,
    /// `#[serde(default)]` for the same reason `finish_reason_source` carries
    /// one: an intent written by a binary that predates the cache-write
    /// dimension has no such key, and replaying it must not fail. Such an
    /// intent settles with the dimension absent — which is exactly what it was
    /// priced at, since the biller falls an absent write rate back to input.
    #[serde(default)]
    cache_write_per_mtok: Option<f64>,
    output_per_mtok: Option<f64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct TelemetryPayload {
    requested_max_tokens: i32,
    stream: bool,
    prompt_bytes: i64,
    message_count: i32,
    tool_count: i32,
    candidate_id: Option<String>,
    basis_rates: Option<RatesPayload>,
    sell_rates: RatesPayload,
    finish_reason: Option<String>,
    /// `#[serde(default)]` for the same reason as `priority` below: an intent
    /// written before the wires carried a real stop reason has no source
    /// field, and replaying it must not fail. Such an intent settles as
    /// `'synthetic'` — which is what it was — see [`Self::to_record`].
    #[serde(default)]
    finish_reason_source: Option<String>,
    #[serde(default)]
    usage_gap: Option<String>,
    shape_ok: Option<bool>,
    /// `#[serde(default)]` keeps pre-knob intents replayable; they settle
    /// with a NULL priority, which is the ledger's word for "predates the
    /// knob", never a guessed `balanced`.
    #[serde(default)]
    priority: Option<String>,
    /// Whether the served attempt dispatched on the customer's own provider
    /// credential (migration 0026).
    ///
    /// `#[serde(default)]` on the same contract as `priority` above, and the
    /// `Option` matters more here than anywhere else in this payload: an
    /// intent written before BYOK existed settles with a NULL `byok`, which is
    /// the ledger's word for "predates the distinction". Defaulting it to
    /// `false` would have the recovery sweep assert about every replayed
    /// pre-BYOK request that it was known NOT to be BYOK — a claim nobody
    /// recorded, written into a table that rejects UPDATE and so could never
    /// be corrected.
    ///
    /// The CHARGE is unaffected either way: `cost_usd` was computed at the
    /// original settle and is replayed verbatim, so this field is provenance,
    /// not arithmetic. A replayed intent cannot be re-priced by it.
    #[serde(default)]
    byok: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct AttemptPayload {
    attempt_no: i16,
    started_at: DateTime<Utc>,
    candidate_id: String,
    upstream_provider: String,
    upstream_model: String,
    outcome: String,
    served: bool,
    latency_ms: i32,
    /// Per-dimension so an intent can carry "output floor known, prompt
    /// unknown" — the shape an abandoned stream produces. `#[serde(default)]`
    /// keeps pre-0007 intents (which carried a whole-usage `usage` object)
    /// replayable: they lose the attempt's token detail, not the charge.
    #[serde(default)]
    tokens: AttemptTokensPayload,
    tokens_estimated: bool,
    cost_basis_usd: Option<String>,
    finish_reason: Option<String>,
    validator_kind: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
struct AttemptTokensPayload {
    input: Option<u64>,
    cached_input: Option<u64>,
    /// `#[serde(default)]` on the same replay grounds as the rest of this
    /// payload: a pre-dimension intent has no key, and `None` is the honest
    /// reading — that attempt's writes were never measured, so its COGS is a
    /// floor and `attempts_cost_basis_complete` says so.
    #[serde(default)]
    cache_write_input: Option<u64>,
    output: Option<u64>,
}

impl SettlementIntent {
    /// Built from a session AND the reservation it settles. The reservation is
    /// a separate argument rather than read back off the session because a
    /// free-lane session holds none — so there is no intent to build, and the
    /// type system says so at the only call site.
    fn new(session: &UsageSession, reservation: &Reservation, record: &UsageRecord) -> Self {
        Self {
            version: SETTLEMENT_INTENT_VERSION,
            user_id: session.user_id,
            require_credits: session.require_credits,
            task_signature: reservation.task_signature.hex.clone(),
            task_signature_scheme: Some(reservation.task_signature.scheme),
            tool_names_sha256: Some(reservation.task_signature.tool_names_sha256.clone()),
            reserved_output_tokens: session.output_bound,
            reserved_cost_usd: reservation.reserved_cost_usd.to_string(),
            estimator_basis: reservation.estimator_basis.as_str().to_owned(),
            tier: record.tier.clone(),
            upstream_provider: record.upstream_provider.clone(),
            upstream_model: record.upstream_model.clone(),
            usage: UsagePayload::new(record.usage),
            cost_usd: record.cost_usd.to_string(),
            byok_catalog_usd: record.byok_catalog_usd.map(|catalog| catalog.to_string()),
            latency_ms: record.latency_ms,
            status: record.status,
            telemetry: TelemetryPayload {
                requested_max_tokens: record.telemetry.requested_max_tokens,
                stream: record.telemetry.stream,
                prompt_bytes: record.telemetry.prompt_bytes,
                message_count: record.telemetry.message_count,
                tool_count: record.telemetry.tool_count,
                candidate_id: record.telemetry.candidate_id.clone(),
                basis_rates: record.telemetry.basis_rates.map(RatesPayload::new),
                sell_rates: RatesPayload::new(record.telemetry.sell_rates),
                finish_reason: record.telemetry.finish_reason.clone(),
                finish_reason_source: record.telemetry.finish_reason_source.map(str::to_owned),
                usage_gap: record.telemetry.usage_gap.map(str::to_owned),
                shape_ok: record.telemetry.shape_ok,
                priority: record
                    .telemetry
                    .priority
                    .map(|priority| priority.as_str().to_owned()),
                byok: record.telemetry.byok,
            },
            attempts: record
                .attempts
                .iter()
                .map(|attempt| AttemptPayload {
                    attempt_no: attempt.attempt_no,
                    started_at: attempt.started_at,
                    candidate_id: attempt.candidate_id.clone(),
                    upstream_provider: attempt.upstream_provider.clone(),
                    upstream_model: attempt.upstream_model.clone(),
                    outcome: attempt.outcome.clone(),
                    served: attempt.served,
                    latency_ms: attempt.latency_ms,
                    tokens: AttemptTokensPayload {
                        input: attempt.tokens.input,
                        cached_input: attempt.tokens.cached_input,
                        cache_write_input: attempt.tokens.cache_write_input,
                        output: attempt.tokens.output,
                    },
                    tokens_estimated: attempt.tokens_estimated,
                    cost_basis_usd: attempt.cost_basis_usd.map(|cost| cost.to_string()),
                    finish_reason: attempt.finish_reason.clone(),
                    validator_kind: attempt.validator_kind.clone(),
                })
                .collect(),
        }
    }

    /// Rebuild the in-memory record the settle SQL binds from. A decimal that
    /// will not parse is a permanent failure, not a retryable one: it means the
    /// payload is corrupt, and the row belongs in quarantine rather than in a
    /// retry loop.
    fn to_record(&self) -> Result<UsageRecord, sqlx::Error> {
        let mut attempts = Vec::with_capacity(self.attempts.len());
        for attempt in &self.attempts {
            attempts.push(AttemptRecord {
                attempt_no: attempt.attempt_no,
                started_at: attempt.started_at,
                candidate_id: attempt.candidate_id.clone(),
                upstream_provider: attempt.upstream_provider.clone(),
                upstream_model: attempt.upstream_model.clone(),
                outcome: attempt.outcome.clone(),
                served: attempt.served,
                latency_ms: attempt.latency_ms,
                tokens: AttemptTokens {
                    input: attempt.tokens.input,
                    cached_input: attempt.tokens.cached_input,
                    cache_write_input: attempt.tokens.cache_write_input,
                    output: attempt.tokens.output,
                },
                tokens_estimated: attempt.tokens_estimated,
                cost_basis_usd: attempt
                    .cost_basis_usd
                    .as_deref()
                    .map(|cost| settlement_decimal(cost, "attempt cost_basis_usd"))
                    .transpose()?,
                finish_reason: attempt.finish_reason.clone(),
                validator_kind: attempt.validator_kind.clone(),
            });
        }
        Ok(UsageRecord {
            tier: self.tier.clone(),
            upstream_provider: self.upstream_provider.clone(),
            upstream_model: self.upstream_model.clone(),
            usage: self.usage.to_usage(),
            cost_usd: settlement_decimal(&self.cost_usd, "cost_usd")?,
            byok_catalog_usd: self
                .byok_catalog_usd
                .as_deref()
                .map(|catalog| settlement_decimal(catalog, "byok_catalog_usd"))
                .transpose()?,
            latency_ms: self.latency_ms,
            status: self.status,
            telemetry: RequestTelemetry {
                requested_max_tokens: self.telemetry.requested_max_tokens,
                stream: self.telemetry.stream,
                prompt_bytes: self.telemetry.prompt_bytes,
                message_count: self.telemetry.message_count,
                tool_count: self.telemetry.tool_count,
                candidate_id: self.telemetry.candidate_id.clone(),
                basis_rates: self.telemetry.basis_rates.map(RatesPayload::to_rates),
                sell_rates: self.telemetry.sell_rates.to_rates(),
                finish_reason: self.telemetry.finish_reason.clone(),
                // Two payload shapes collapse to the same answer here, and
                // the fallback is 'synthetic' rather than NULL for both.
                //
                // An intent written before this field existed carried a
                // synthesized reason by definition — nothing else could
                // produce one then — so it must replay as 'synthetic' exactly
                // as it would have before, not lose the label it had.
                //
                // A payload carrying an UNRECOGNIZED token lands on the same
                // fallback: `finish_reason_source_from_keyword` rejects it to
                // None and `.or` then supplies 'synthetic'. That is a
                // deliberate downgrade, not a passthrough — the alternative is
                // handing the INSERT a value migration 0004's CHECK refuses,
                // which would abort the settle transaction rather than
                // mislabel one row. The guarantee this expression makes is
                // narrow and worth stating exactly: whatever the payload says,
                // only a CHECK-permitted token ever reaches the ledger.
                finish_reason_source: self
                    .telemetry
                    .finish_reason_source
                    .as_deref()
                    .and_then(finish_reason_source_from_keyword)
                    .or(Some(FINISH_REASON_SYNTHETIC)),
                usage_gap: self
                    .telemetry
                    .usage_gap
                    .as_deref()
                    .and_then(UsageGap::from_keyword)
                    .map(UsageGap::as_str),
                shape_ok: self.telemetry.shape_ok,
                priority: self
                    .telemetry
                    .priority
                    .as_deref()
                    .and_then(Priority::from_keyword),
                byok: self.telemetry.byok,
            },
            attempts,
        })
    }

    fn reserved_cost_snapshot(&self) -> Result<Decimal, sqlx::Error> {
        settlement_decimal(&self.reserved_cost_usd, "reserved_cost_usd")
    }
}

impl UsagePayload {
    fn new(usage: OpenAiUsage) -> Self {
        Self {
            prompt_tokens: usage.prompt_tokens,
            cached_input_tokens: usage.cached_input_tokens(),
            cache_write_input_tokens: usage.cache_write_tokens(),
            completion_tokens: usage.completion_tokens,
            total_tokens: usage.total_tokens,
        }
    }

    fn to_usage(self) -> OpenAiUsage {
        OpenAiUsage {
            prompt_tokens: self.prompt_tokens,
            completion_tokens: self.completion_tokens,
            total_tokens: self.total_tokens,
            prompt_tokens_details: (self.cached_input_tokens > 0
                || self.cache_write_input_tokens > 0)
                .then_some(PromptTokenDetails {
                    cached_tokens: self.cached_input_tokens,
                    cache_write_tokens: self.cache_write_input_tokens,
                }),
        }
    }
}

impl RatesPayload {
    fn new(rates: ModelRates) -> Self {
        Self {
            input_per_mtok: rates.input_per_mtok,
            cached_input_per_mtok: rates.cached_input_per_mtok,
            cache_write_per_mtok: rates.cache_write_per_mtok,
            output_per_mtok: rates.output_per_mtok,
        }
    }

    fn to_rates(self) -> ModelRates {
        ModelRates {
            input_per_mtok: self.input_per_mtok,
            cached_input_per_mtok: self.cached_input_per_mtok,
            cache_write_per_mtok: self.cache_write_per_mtok,
            output_per_mtok: self.output_per_mtok,
        }
    }
}

fn settlement_decimal(value: &str, field: &'static str) -> Result<Decimal, sqlx::Error> {
    Decimal::from_str(value).map_err(|_| {
        sqlx::Error::Protocol(format!(
            "settlement payload field {field} is not a decimal number"
        ))
    })
}

/// Whether this request may encumber NOTHING for the BYOK fee, because the
/// whole of it provably lands inside the customer's remaining monthly allowance
/// (migration 0027).
///
/// # The three conditions, and why each is necessary
///
/// 1. **The route can dispatch BYOK at all** (`catalog_basis` is `Some`). A
///    house-only route is priced at catalog and the allowance does not touch
///    it.
/// 2. **Every rung is BYOK** (`wholly_byok`). This is the same quantifier
///    `crate::api::byok_reservation_rate` uses and it is necessary for the same
///    reason: a route that could serve from ZeroRouter's own credential can
///    settle at the FULL catalog price, which the allowance does not discount.
///    Reserving zero for one of those would deliver priced inference with no
///    encumbrance at all.
/// 3. **The worst case fits in what is left** — where "what is left" subtracts
///    both what has settled this month and what this user's in-flight requests
///    have already committed. The committed term is the one that makes this
///    safe under concurrency: without it, k simultaneous requests each read the
///    same remaining allowance, each fit inside it individually, and together
///    overrun it, with every one of them holding a zero reservation that the
///    settle debit is then clamped to.
///
/// # Why the worst case and not the expected case
///
/// `catalog_basis` is priced from the reservation's byte-bound usage at the
/// worst-case rate table, exactly like the reservation it replaces, so the
/// figure compared here can never be below what the request actually settles
/// at. The direction is the same one `sized_reservation` argues for: being
/// wrong here must mean encumbering a customer briefly for a request that turns
/// out to be free, never delivering a billable request with nothing held
/// against it.
fn reserves_no_byok_fee(byok: ByokReservation, consumed: Decimal, committed: Decimal) -> bool {
    let Some(basis) = byok.catalog_basis else {
        return false;
    };
    byok.wholly_byok && basis <= crate::byok::remaining_allowance(consumed + committed)
}

/// Whether one spend ceiling still admits `additional` on top of what is
/// already settled and reserved against it.
///
/// Two conditions, both inherited verbatim from B0's single-scope check: a
/// ceiling already reached exactly admits nothing (so a zero-cost reservation
/// cannot slip through an exhausted cap), and the projection must land at or
/// below the ceiling.
fn spend_within_cap(
    settled: Decimal,
    reserved: Decimal,
    additional: Decimal,
    cap: Decimal,
) -> bool {
    let committed = settled + reserved;
    committed < cap && committed + additional <= cap
}

/// Velocity counterpart of [`spend_within_cap`]. Saturating on the committed
/// side and checked on the projection, so an overflowing projection is refused
/// rather than wrapping into an admission.
fn velocity_within_cap(settled: i64, reserved: i64, additional: i64, cap: i64) -> bool {
    settled.saturating_add(reserved) < cap
        && settled
            .checked_add(reserved)
            .and_then(|committed| committed.checked_add(additional))
            .is_some_and(|projected| projected <= cap)
}

/// The most live (non-disabled) keys one user may hold at once.
pub const MAX_ACTIVE_KEYS_PER_USER: i64 = 20;
/// The most keys one user may CREATE inside [`KEY_CREATION_WINDOW_HOURS`],
/// counting keys they have since disabled.
pub const MAX_KEYS_CREATED_PER_WINDOW: i64 = 20;
/// Trailing window the creation throttle counts over.
pub const KEY_CREATION_WINDOW_HOURS: i64 = 24;

/// Whether a user may mint another API key.
pub enum KeyMintAdmission {
    Allowed,
    LimitReached,
    /// The account is frozen (migration 0009). A freeze that stopped inference
    /// but still handed out fresh credentials would be a freeze in name only —
    /// the new key would be refused at admission anyway, so minting it is at
    /// best a confusing dead end and at worst a hole the moment any future path
    /// forgets the admission check.
    AccountFrozen,
}

/// Decide whether `user_id` may mint another API key, inside the caller's
/// transaction.
///
/// Two limits, both required:
///
/// 1. **Active-key cap** — at most [`MAX_ACTIVE_KEYS_PER_USER`] non-disabled
///    keys. This is the original limit and it counts live keys only.
/// 2. **Creation throttle** — at most [`MAX_KEYS_CREATED_PER_WINDOW`] keys
///    *created* in the trailing [`KEY_CREATION_WINDOW_HOURS`], counting
///    disabled ones. Limit 1 alone is resettable: disabling a key is a flag
///    flip, so a user could exhaust a key's quota, disable it, mint a fresh one
///    and repeat without bound. Counting creations over a window makes the
///    churn itself the scarce resource.
///
/// The caller must already hold a serializing lock on the owning user (both
/// mint paths take `SELECT ... FROM users WHERE id = $1 FOR UPDATE`), otherwise
/// two concurrent mints can each observe a count below the limit.
///
/// Scope note: this governs the SELF-SERVICE mint paths only —
/// `portal::create_key`, `portal::ensure_playground_key`, and the device-claim
/// mint in [`crate::device`]. The `admin mint-key` CLI is operator-only (it
/// needs database credentials, not a session) and is deliberately left exempt,
/// so an operator can always issue a key for a user who has hit the throttle.
///
/// `ensure_playground_key` disables the key it is replacing before calling
/// this, which is why the two limits above are counted differently on purpose:
/// a replacement nets zero ACTIVE keys and so must not meet that cap, but it is
/// still a creation and must meet the trailing-window throttle. Anything that
/// let the playground mint past this call would make the throttle optional for
/// whichever surface forgot it.
///
/// The freeze check (migration 0009) lives here for the same reason the two
/// limits do: both self-service mint paths already funnel through this call
/// under the owning user's row lock, so one check covers the portal and the
/// device grant and cannot be forgotten by only one of them.
pub async fn admit_key_mint(
    connection: &mut PgConnection,
    user_id: Uuid,
) -> Result<KeyMintAdmission, sqlx::Error> {
    let frozen =
        sqlx::query_scalar::<_, Option<DateTime<Utc>>>("SELECT frozen_at FROM users WHERE id = $1")
            .bind(user_id)
            .fetch_optional(&mut *connection)
            .await?;
    if frozen.flatten().is_some() {
        return Ok(KeyMintAdmission::AccountFrozen);
    }
    let (active_keys, recently_created_keys) = sqlx::query_as::<_, (i64, i64)>(
        r#"
        SELECT
            COUNT(*) FILTER (WHERE NOT disabled) AS active_keys,
            COUNT(*) FILTER (
                WHERE created_at > NOW() - ($2 * INTERVAL '1 hour')
            ) AS recently_created_keys
        FROM api_keys
        WHERE user_id = $1
        "#,
    )
    .bind(user_id)
    .bind(KEY_CREATION_WINDOW_HOURS)
    .fetch_one(connection)
    .await?;
    if active_keys >= MAX_ACTIVE_KEYS_PER_USER
        || recently_created_keys >= MAX_KEYS_CREATED_PER_WINDOW
    {
        return Ok(KeyMintAdmission::LimitReached);
    }
    Ok(KeyMintAdmission::Allowed)
}

fn checked_token_count(value: u64, field: &'static str) -> Result<i32, sqlx::Error> {
    i32::try_from(value)
        .map_err(|_| sqlx::Error::Protocol(format!("{field} exceeds the database integer range")))
}

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "::1")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn required_env(name: &str) -> Result<String> {
    let value = env::var(name).unwrap_or_default();
    if value.trim().is_empty() {
        bail!("{name} is required")
    }
    Ok(value)
}

pub fn parse_decimal(value: &str, field: &str) -> Result<Decimal> {
    Decimal::from_str(value).with_context(|| format!("{field} must be a decimal number"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every registered migration's SHA-384 digest, computed OUTSIDE sqlx
    /// (`shasum -a 384 migrations/*.sql`) so this table is not merely sqlx
    /// agreeing with itself.
    ///
    /// This is the boot-safety pin for a sqlx upgrade. sqlx stores each
    /// applied migration's checksum in `_sqlx_migrations` and refuses to
    /// start when the recomputed value disagrees
    /// (`MigrateError::VersionMismatch`), so a release that changed how the
    /// checksum is derived would brick every database that already ran these
    /// — production first. Pinning to a digest an outside tool computes means
    /// this test fails on such a change instead of production doing so.
    ///
    /// It is equally the tripwire AGENTS.md asks for on editing an applied
    /// migration: touching one byte of any file below — a comment included —
    /// fails here.
    const MIGRATION_FILE_DIGESTS: &[(i64, &str)] = &[
        (
            1,
            "67648dc6f4d3bef358b65569ffa742819ac533ecd2e81bc21964d9bf847a5a76381ea778532163d55f45b3e95afe4529",
        ),
        (
            2,
            "aa83387bc777f0bde4b4ac9f4af82bcc5912636a5d3d3b706a73df66da425af5eb92fe645e43c68cc2872b4cf3a71d66",
        ),
        (
            3,
            "86d1ed20c5330fd72e4d173674f5271ff9b7c51ca7bcb29e11d6bdcc4d6ca3e02ae8dc8f9d8a92a996886ad98bd2b272",
        ),
        (
            4,
            "d640b972a9dbda9e0adedcfc03870698bf6a566f9ba19b14e5814efa91735154e5034047b76bc6b5ade62dcacf8bafc5",
        ),
        (
            5,
            "e40e89cdcbd86593093b65c97af364025f117304c4e90f43a0152ffc1bba6c19d00020fe800e2fc97144a678f5a6c9cc",
        ),
        (
            6,
            "36e9f0b26cd298465301d8edf3c10c1ee8ae1ddc3fa3ed9560e91f6b128375184cd130fd87eee2b719b58f4faa33308a",
        ),
        (
            7,
            "ef39547370f8692a99a863d180379b6acd8aee19e30db650c6d39c35377a7cfabbf4b94961445c06f3a7046460b98b63",
        ),
        (
            8,
            "9dddb7273978dfd7fa20be37e7e14f65dc3f222e07be25311ee11dcd0ccc26750b9db10646c7fb5da00a3fab17bb39ef",
        ),
        (
            9,
            "9e5e0e3775c3452894bdbefa475395193231423851092526165ff27ec8bf1bd56eee08077b0e928b8633a786159ccba6",
        ),
        (
            13,
            "cbb0a9d2de84a808c6df2b964d0ff286e7da56e9363ac1390e52d9ccc80fae1fbda724724ec4c6519575d4dc0428d872",
        ),
        (
            14,
            "1b52d070e8b46364609dfc34e2573faf64c3f2b83186c41e76913e33f6ead44f668840e035841fb0bce2413408a84eab",
        ),
        (
            15,
            "ddb2439b38eb107cf3ca2a30e9b5476fe05e55849ba655b4a6ba76b6d009bccd430342feb29d4444bd3dfc1713867773",
        ),
        (
            16,
            "88f0378d9c52d59c38a6cae304daeaa16b2e6fa51a7ddfe62e15eb36d7206a4f4a4e4a4af844aff33715dbe3990f6d97",
        ),
        (
            17,
            "ccfa72abb1c6cc37c6e50a9d381ea1a9c5777cbcee69de09275ec46af6e90b1ade18127e9b072e05f5510ebf9b6c5723",
        ),
        (
            18,
            "a1d66ac93f92488f8b197721ee66f252d9ed75210625c51f2282630e5cb9bdd48704fa22a13356418d2eecadfc601b5a",
        ),
        (
            19,
            "bfbeb6d4cd9d47841b2f6e67f6fb44f7193b3b4d17c310736cd740100fa72682a400a60430d78f61bc2d0d6119e4f784",
        ),
        (
            20,
            "80c97b5bd7e8fecded3f2812159f8f7ab3fb0cc99188c7136746b6bc73ba9cc30a1faad5a1669dd2fd07016de0a3ef88",
        ),
        (
            21,
            "f28f51fb29e6b7f3b7ba0f11b8a1cbead2a7f4aa76a88e9e764c972aabf5d2046e498c48b078a733a3f6f49ccf90d430",
        ),
        (
            22,
            "45e1ea16f22570b2fc62801486000209410eb4d8277a5d74b41d0147febdcf18467b265e8ce1950bee5db77fde41b5b2",
        ),
        (
            23,
            "133bf53bfe04d35801e3f7b213beb6bcf1ffefe2051efeb65dd73dc47910058b76a7e8445035e2cc83400950dc875b09",
        ),
        (
            24,
            "eed2000ec907fb7f456ca751886d59c5254eac1b33a32dcb1f71bf35b3e8bd05bd9e2d6beddaf5d00d9efe77595953fa",
        ),
        (
            25,
            "a581874b305bd8c87ddff506fcf9b9618b79d74a346977898fc45b15ec00cfa3d2e6dd648034cdfa8f6d97d024f423f8",
        ),
        (
            26,
            "41046b0ab582a6aeab7ab4a23ff03dfd10b097793c5fe4cc2299b57a440ed806bcc52f37c02a927f051c44c83ce8fc1d",
        ),
        (
            27,
            "f511728c1e242866fd5989ed300fb64e123367e71ea0fd1f9034c088eadd707f4d8f824120892f1dd0a42b64bb06bde5",
        ),
        (
            28,
            "05d8fb840877e1fd00f6e36431aec09c79fb4afbc2163337fad281eea8eb1a5208833598c869ea92f002ab646ed90469",
        ),
        (
            29,
            "1c09047e181df7174121bf1b9c09d68a74ec44a824ef81bb04804b93f134abb4c3996a3b6a2a690bd0c3440081cd20fe",
        ),
        (
            30,
            "5370326b9210dde52c526aedceec281b79619b83e1b4adaf6d1e4cbc96ee894938feb666c8dfae813b3be3b6c56f4f72",
        ),
        (
            31,
            "574b50c16db8ffdb41c763f98b75234d273dd672df451c1728fc70b5214e9195548a37326399fb0c000693542c3ab677",
        ),
    ];

    #[test]
    fn migration_checksums_match_file_digests() {
        let migrator = migrator();
        let registered: Vec<(i64, String)> = migrator
            .iter()
            .map(|migration| (migration.version, hex::encode(&migration.checksum)))
            .collect();
        let expected: Vec<(i64, String)> = MIGRATION_FILE_DIGESTS
            .iter()
            .map(|(version, digest)| (*version, (*digest).to_owned()))
            .collect();
        assert_eq!(
            registered, expected,
            "a registered migration's checksum no longer matches the digest of its file; \
             every database that already applied it will refuse to boot"
        );
    }

    /// The versions are what `_sqlx_migrations` keys on, so a duplicate or a
    /// reordering is as damaging as a changed checksum: sqlx compares by
    /// version, applies in iteration order, and errors on an applied version
    /// the source no longer offers (`MigrateError::VersionMissing`). The gaps
    /// (10, 11, 12) are burned numbers AGENTS.md says to expect.
    #[test]
    fn migration_versions_are_unique_and_strictly_increasing() {
        let versions: Vec<i64> = migrator()
            .iter()
            .map(|migration| migration.version)
            .collect();
        assert!(
            versions.windows(2).all(|pair| pair[0] < pair[1]),
            "migrations must stay in strictly increasing version order: {versions:?}"
        );
        assert_eq!(versions.len(), MIGRATION_FILE_DIGESTS.len());
    }

    /// The second way a sqlx upgrade can brick a boot. sqlx 0.9 turned the
    /// migrations bookkeeping table into a configurable field; 0.8 hardcoded
    /// `_sqlx_migrations`. Pointing it anywhere else would make sqlx see an
    /// empty history and re-run all 27 migrations against a populated
    /// production database — sqlx's own docs call that data loss or
    /// corruption. Nothing but this literal is correct.
    #[test]
    fn migrations_table_is_the_one_production_already_wrote() {
        assert_eq!(migrator().table_name, "_sqlx_migrations");
        assert!(
            migrator().create_schemas.is_empty(),
            "the migrator must not create schemas; the router's tables live in `public`"
        );
    }

    /// Nothing here may be a down migration or run outside a transaction: the
    /// former would be reverted by `undo`, the latter would leave a partially
    /// applied schema behind on failure with no rollback.
    #[test]
    fn migrations_are_forward_only_and_transactional() {
        for migration in migrator().iter() {
            assert_eq!(
                migration.migration_type,
                MigrationType::Simple,
                "migration {} must be a forward-only simple migration",
                migration.version
            );
            assert!(
                !migration.no_tx,
                "migration {} must run inside a transaction",
                migration.version
            );
        }
    }

    #[test]
    fn token_counts_fail_instead_of_saturating() {
        assert_eq!(
            checked_token_count(i32::MAX as u64, "tokens").expect("i32 max should fit"),
            i32::MAX
        );
        assert!(checked_token_count(i32::MAX as u64 + 1, "tokens").is_err());
    }

    #[test]
    fn spend_cap_refuses_at_the_ceiling_and_past_the_projection() {
        let cap = Decimal::from(20);
        assert!(spend_within_cap(
            Decimal::from(5),
            Decimal::from(5),
            Decimal::from(10),
            cap
        ));
        // The projection may land exactly on the ceiling.
        assert!(spend_within_cap(
            Decimal::from(19),
            Decimal::ZERO,
            Decimal::ONE,
            cap
        ));
        // ...but one cent past it is refused.
        assert!(!spend_within_cap(
            Decimal::from(19),
            Decimal::ZERO,
            Decimal::from(2),
            cap
        ));
        // A ceiling already reached admits nothing, not even a zero-cost
        // reservation: that is what stops a free request from being smuggled
        // past an exhausted cap.
        assert!(!spend_within_cap(
            Decimal::from(20),
            Decimal::ZERO,
            Decimal::ZERO,
            cap
        ));
        assert!(!spend_within_cap(
            Decimal::from(15),
            Decimal::from(5),
            Decimal::ZERO,
            cap
        ));
    }

    #[test]
    fn velocity_cap_refuses_at_the_ceiling_and_on_overflow() {
        assert!(velocity_within_cap(400, 400, 200, 1_000));
        assert!(!velocity_within_cap(400, 400, 201, 1_000));
        assert!(!velocity_within_cap(1_000, 0, 0, 1_000));
        assert!(!velocity_within_cap(600, 400, 0, 1_000));
        // An overflowing projection must fail closed rather than wrap.
        assert!(!velocity_within_cap(1, i64::MAX, 1, i64::MAX));
        assert!(!velocity_within_cap(0, 0, i64::MAX, 10));
    }

    #[test]
    fn key_creation_throttle_is_not_looser_than_the_active_cap() {
        // The throttle must be able to bite before the active-key cap does,
        // otherwise disable-and-remint stays free: a user who disables every
        // key they mint never accumulates active keys.
        const { assert!(MAX_KEYS_CREATED_PER_WINDOW <= MAX_ACTIVE_KEYS_PER_USER) };
        const { assert!(KEY_CREATION_WINDOW_HOURS > 0) };
    }
}

/// One provider's trailing-window COGS: what serving cost us (served
/// attempts, from the settled rows) and what the walk burnt beside it
/// (non-served attempts). `unpriced_rows` counts rows whose basis could not
/// be captured — the sums are labeled lower bounds exactly as the attempts
/// ledger documents, never silently complete.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct ProviderCogs {
    pub provider: String,
    pub served_cogs_usd: Decimal,
    pub walk_cogs_usd: Decimal,
    pub served_requests: i64,
    pub unpriced_rows: i64,
    /// Attempt rows whose basis is a token-count floor rather than a
    /// provider usage report: included in `walk_cogs_usd`, counted here so
    /// the sum reads as the labeled lower bound it is.
    pub estimated_rows: i64,
}

/// The treasury view's substrate: per-provider spend over a trailing
/// window, for reconciling against provider invoices and sizing the
/// prepaid deposits each upstream account needs.
pub async fn provider_cogs(pool: &PgPool, days: i32) -> Result<Vec<ProviderCogs>, sqlx::Error> {
    let served = sqlx::query_as::<_, (String, Decimal, i64, i64)>(
        r#"
        SELECT upstream_provider,
               COALESCE(SUM(cost_basis_usd), 0),
               COUNT(*),
               COUNT(*) FILTER (WHERE cost_basis_usd IS NULL)
        FROM usage_events
        WHERE ts >= NOW() - ($1 * INTERVAL '1 day')
        GROUP BY upstream_provider
        "#,
    )
    .bind(days)
    .fetch_all(pool)
    .await?;
    // Window caveat, documented rather than hidden: settled rows window on
    // settle time, attempt rows on (backdated) attempt-start time, so a
    // request spanning the cutoff splits its two sides across adjacent
    // windows. Provider invoices bucket on their own clocks anyway; this
    // view reconciles to the dollar over any window materially wider than
    // one request's lifetime.
    let walk = sqlx::query_as::<_, (String, Decimal, i64, i64)>(
        r#"
        SELECT upstream_provider,
               COALESCE(SUM(cost_basis_usd), 0),
               COUNT(*) FILTER (WHERE cost_basis_usd IS NULL),
               COUNT(*) FILTER (WHERE tokens_estimated)
        FROM request_attempts
        WHERE NOT served AND ts >= NOW() - ($1 * INTERVAL '1 day')
        GROUP BY upstream_provider
        "#,
    )
    .bind(days)
    .fetch_all(pool)
    .await?;
    let mut by_provider: std::collections::BTreeMap<String, ProviderCogs> = served
        .into_iter()
        .map(|(provider, served_cogs_usd, served_requests, unpriced)| {
            (
                provider.clone(),
                ProviderCogs {
                    provider,
                    served_cogs_usd,
                    walk_cogs_usd: Decimal::ZERO,
                    served_requests,
                    unpriced_rows: unpriced,
                    estimated_rows: 0,
                },
            )
        })
        .collect();
    for (provider, walk_cogs_usd, unpriced, estimated) in walk {
        let entry = by_provider
            .entry(provider.clone())
            .or_insert_with(|| ProviderCogs {
                provider,
                served_cogs_usd: Decimal::ZERO,
                walk_cogs_usd: Decimal::ZERO,
                served_requests: 0,
                unpriced_rows: 0,
                estimated_rows: 0,
            });
        entry.walk_cogs_usd = walk_cogs_usd;
        entry.unpriced_rows += unpriced;
        entry.estimated_rows = estimated;
    }
    Ok(by_provider.into_values().collect())
}
