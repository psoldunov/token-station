//! Token accounting from local CLI logs.
//!
//! Providers scan their logs into [`TokenEvent`]s; a [`TokenLedger`] de-duplicates
//! them, keeps a bounded time window and aggregates reports.

use std::collections::{BTreeMap, HashMap};

use jiff::civil::Date;
use jiff::tz::{AmbiguousOffset, TimeZone};
use jiff::{Timestamp, ToSpan};

use crate::pricing::Pricing;
use crate::snapshot::{ModelTotals, TokenReport, TokenTotals};

/// Token counts for one request, in disjoint buckets.
///
/// Providers must normalize to these semantics: `input` excludes cached input,
/// `cache_read`/`cache_write` are cache hits/creations, `output` includes
/// reasoning, and `reasoning` is the informational subset of `output`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TokenCounts {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub reasoning: u64,
}

impl TokenCounts {
    #[must_use]
    pub fn total(&self) -> u64 {
        self.input
            .saturating_add(self.output)
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write)
    }

    /// Prompt-side tokens, used to pick the long-context price tier.
    #[must_use]
    pub fn prompt_tokens(&self) -> u64 {
        self.input
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write)
    }

    #[must_use]
    pub fn plus(&self, other: &TokenCounts) -> TokenCounts {
        TokenCounts {
            input: self.input.saturating_add(other.input),
            output: self.output.saturating_add(other.output),
            cache_read: self.cache_read.saturating_add(other.cache_read),
            cache_write: self.cache_write.saturating_add(other.cache_write),
            reasoning: self.reasoning.saturating_add(other.reasoning),
        }
    }
}

/// One billed request found in a local log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenEvent {
    /// Unix seconds.
    pub timestamp: i64,
    pub model: String,
    pub counts: TokenCounts,
    /// Unique per request; duplicates (retries, re-logged messages) are dropped.
    pub dedup_key: String,
}

/// De-duplicated events within a retention window.
#[derive(Debug, Clone, Default)]
pub struct TokenLedger {
    events: HashMap<String, TokenEvent>,
}

impl TokenLedger {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.events.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// Ledger with `events` added. When an event's key is already present, the
    /// event with the larger total token count wins: streamed content-block
    /// lines for the same request can carry partial usage before the final
    /// line reports the full count, and the smaller one must not shadow it.
    #[must_use]
    pub fn with_events(self, events: impl IntoIterator<Item = TokenEvent>) -> TokenLedger {
        let mut map = self.events;
        for event in events {
            map.entry(event.dedup_key.clone())
                .and_modify(|existing| {
                    if event.counts.total() > existing.counts.total() {
                        *existing = event.clone();
                    }
                })
                .or_insert(event);
        }
        TokenLedger { events: map }
    }

    /// Ledger without events older than `cutoff` (Unix seconds).
    #[must_use]
    pub fn pruned(self, cutoff: i64) -> TokenLedger {
        TokenLedger {
            events: self
                .events
                .into_iter()
                .filter(|(_, e)| e.timestamp >= cutoff)
                .collect(),
        }
    }

    /// Aggregate today (local calendar day of `now` in `tz`) and the last 7 local days.
    ///
    /// `now` is the reference instant, `tz` defines the day boundaries and
    /// `pricing` prices each model. Returns the aggregated [`TokenReport`].
    #[must_use]
    pub fn report(&self, now: Timestamp, tz: &TimeZone, pricing: &Pricing) -> TokenReport {
        let today = tz.to_datetime(now).date();
        let today_start = local_day_start(tz, today);
        let week_start = today
            .checked_sub(6.days())
            .map_or(today_start, |d| local_day_start(tz, d));

        let today_events = self.events.values().filter(|e| e.timestamp >= today_start);
        let week_events: Vec<&TokenEvent> = self
            .events
            .values()
            .filter(|e| e.timestamp >= week_start)
            .collect();

        let mut per_model: BTreeMap<&str, Vec<&TokenEvent>> = BTreeMap::new();
        for e in &week_events {
            per_model.entry(e.model.as_str()).or_default().push(e);
        }
        let mut by_model: Vec<ModelTotals> = per_model
            .into_iter()
            .map(|(model, events)| ModelTotals {
                model: model.to_string(),
                totals: totals(events.into_iter(), pricing),
            })
            .collect();
        by_model.sort_by(|a, b| {
            let cost = |m: &ModelTotals| m.totals.cost_usd.unwrap_or(0.0);
            cost(b)
                .total_cmp(&cost(a))
                .then(b.totals.total.cmp(&a.totals.total))
        });

        TokenReport {
            today: totals(today_events, pricing),
            last7_days: totals(week_events.into_iter(), pricing),
            by_model,
            updated_at: now.as_second(),
        }
    }
}

fn totals<'a>(events: impl Iterator<Item = &'a TokenEvent>, pricing: &Pricing) -> TokenTotals {
    events.fold(TokenTotals::default(), |acc, e| {
        let c = &e.counts;
        let cost = pricing.cost(&e.model, c);
        TokenTotals {
            input: acc.input.saturating_add(c.input),
            output: acc.output.saturating_add(c.output),
            cache_read: acc.cache_read.saturating_add(c.cache_read),
            cache_write: acc.cache_write.saturating_add(c.cache_write),
            reasoning: acc.reasoning.saturating_add(c.reasoning),
            total: acc.total.saturating_add(c.total()),
            cost_usd: match (acc.cost_usd, cost) {
                (Some(a), Some(b)) => Some(a + b),
                (a, b) => a.or(b),
            },
            unpriced_tokens: acc.unpriced_tokens.saturating_add(if cost.is_none() {
                c.total()
            } else {
                0
            }),
            requests: acc.requests.saturating_add(1),
        }
    })
}

/// Unix seconds of the first instant of `date` in `tz`.
///
/// When midnight does not exist in `tz` (a DST gap), the day starts at the
/// transition that opened the gap: the first instant whose local date is
/// `date`, even when the gap began before midnight. If `tz` cannot place the
/// date at all, midnight UTC is used.
pub fn local_day_start(tz: &TimeZone, date: Date) -> i64 {
    let midnight = date.at(0, 0, 0, 0);
    let ambiguous = tz.to_ambiguous_timestamp(midnight);
    let start = match ambiguous.offset() {
        AmbiguousOffset::Gap { after, .. } => after
            .to_timestamp(midnight)
            .ok()
            .and_then(|before_gap| tz.following(before_gap).next())
            .map(|transition| transition.timestamp()),
        _ => ambiguous.compatible().ok(),
    };
    start
        .or_else(|| TimeZone::UTC.to_timestamp(midnight).ok())
        .map_or(0, Timestamp::as_second)
}

#[cfg(test)]
mod tests {
    use jiff::tz;

    use super::*;

    /// Builds the `Timestamp` for Unix seconds `seconds`.
    ///
    /// # Panics
    ///
    /// When `seconds` is outside the range `Timestamp` supports.
    fn at(seconds: i64) -> Timestamp {
        Timestamp::from_second(seconds).unwrap()
    }

    /// Builds a test event from its dedup `key`, Unix-second `ts`, `model`,
    /// and `input`/`output` counts.
    fn ev(key: &str, ts: i64, model: &str, input: u64, output: u64) -> TokenEvent {
        TokenEvent {
            timestamp: ts,
            model: model.into(),
            counts: TokenCounts {
                input,
                output,
                ..TokenCounts::default()
            },
            dedup_key: key.into(),
        }
    }

    /// Pricing table with the single model `m-a` (1.0 per input, 2.0 per output token).
    fn pricing() -> Pricing {
        Pricing::from_litellm_json(
            r#"{"m-a": {"input_cost_per_token": 1.0, "output_cost_per_token": 2.0}}"#,
        )
        .unwrap()
    }

    /// 2026-09-28 12:00:00 UTC.
    const NOON: i64 = 1_790_596_800;

    #[test]
    fn dedup_keeps_the_larger_total_when_the_smaller_arrives_first() {
        let smaller_first = TokenLedger::new()
            .with_events([ev("k1", NOON, "m-a", 1, 1), ev("k1", NOON, "m-a", 99, 99)])
            .with_events([ev("k2", NOON, "m-a", 1, 0)]);
        assert_eq!(smaller_first.len(), 2);
        let r = smaller_first.report(at(NOON), &TimeZone::UTC, &pricing());
        assert_eq!(r.today.input, 99 + 1);
        assert_eq!(r.today.requests, 2);
    }

    #[test]
    fn dedup_keeps_the_larger_total_when_it_arrives_first() {
        let larger_first = TokenLedger::new()
            .with_events([ev("k1", NOON, "m-a", 99, 99), ev("k1", NOON, "m-a", 1, 1)]);
        assert_eq!(larger_first.len(), 1);
        let r = larger_first.report(at(NOON), &TimeZone::UTC, &pricing());
        assert_eq!(r.today.input, 99);
    }

    #[test]
    fn splits_today_and_week_in_local_time() {
        let tz = tz::offset(3).to_time_zone();
        let now = at(NOON);
        let l = TokenLedger::new().with_events([
            ev("today", NOON - 3600, "m-a", 10, 0),
            ev(
                "23:30-local-yesterday",
                NOON - 15 * 3600 - 1800,
                "m-a",
                20,
                0,
            ),
            ev("six-days", NOON - 6 * 86_400, "m-a", 40, 0),
            ev("eight-days", NOON - 8 * 86_400, "m-a", 80, 0),
        ]);
        let r = l.report(now, &tz, &pricing());
        assert_eq!(r.today.input, 10);
        assert_eq!(r.last7_days.input, 70);
        assert_eq!(r.updated_at, NOON);
    }

    #[test]
    fn day_boundaries_follow_dst_in_new_york() {
        let ny = TimeZone::get("America/New_York").unwrap();
        let day = |y, m, d| local_day_start(&ny, jiff::civil::date(y, m, d));
        assert_eq!(day(2026, 3, 8) - day(2026, 3, 7), 86_400);
        assert_eq!(day(2026, 3, 9) - day(2026, 3, 8), 23 * 3600);
        assert_eq!(day(2026, 11, 1) - day(2026, 10, 31), 86_400);
        assert_eq!(day(2026, 11, 2) - day(2026, 11, 1), 25 * 3600);

        let now = ny
            .to_timestamp(jiff::civil::date(2026, 3, 8).at(23, 30, 0, 0))
            .unwrap();
        let l = TokenLedger::new().with_events([
            ev("today", now.as_second() - 20 * 3600, "m-a", 1, 0),
            ev("before", day(2026, 3, 8) - 1, "m-a", 2, 0),
            ev("week-edge", day(2026, 3, 2), "m-a", 4, 0),
            ev("too-old", day(2026, 3, 2) - 1, "m-a", 8, 0),
        ]);
        let r = l.report(now, &ny, &pricing());
        assert_eq!(r.today.input, 1);
        assert_eq!(r.last7_days.input, 7);
    }

    #[test]
    fn a_day_whose_midnight_is_skipped_starts_after_the_gap() {
        let santiago = TimeZone::get("America/Santiago").unwrap();
        let start = local_day_start(&santiago, jiff::civil::date(2026, 9, 6));
        let after_gap: Timestamp = "2026-09-06T04:00:00Z".parse().unwrap();
        assert_eq!(start, after_gap.as_second());
    }

    #[test]
    fn a_gap_that_opens_before_midnight_starts_the_day_at_its_transition() {
        let tz = TimeZone::posix("EST5EDT,M3.2.6/23:30,M11.1.0/2").unwrap();
        let start = local_day_start(&tz, jiff::civil::date(2026, 3, 15));
        let transition: Timestamp = "2026-03-15T04:30:00Z".parse().unwrap();
        assert_eq!(start, transition.as_second());
    }

    #[test]
    fn prices_and_tracks_unpriced_tokens() {
        let l = TokenLedger::new().with_events([
            ev("a", NOON, "m-a", 3, 1),
            ev("b", NOON, "unknown-model", 5, 5),
        ]);
        let r = l.report(at(NOON), &TimeZone::UTC, &pricing());
        assert_eq!(r.today.cost_usd, Some(3.0 * 1.0 + 1.0 * 2.0));
        assert_eq!(r.today.unpriced_tokens, 10);
        assert_eq!(r.today.total, 14);
        assert_eq!(r.by_model[0].model, "m-a");
        assert_eq!(r.by_model[1].totals.cost_usd, None);
    }

    #[test]
    fn empty_ledger_reports_zero_without_cost() {
        let r = TokenLedger::new().report(at(NOON), &TimeZone::UTC, &pricing());
        assert_eq!(r.today, TokenTotals::default());
        assert!(r.by_model.is_empty());
    }

    #[test]
    fn pruned_drops_old_events() {
        let l = TokenLedger::new()
            .with_events([ev("old", 10, "m-a", 1, 1), ev("new", 100, "m-a", 1, 1)])
            .pruned(50);
        assert_eq!(l.len(), 1);
    }

    #[test]
    fn counts_total_excludes_reasoning() {
        let c = TokenCounts {
            input: 1,
            output: 10,
            cache_read: 100,
            cache_write: 1000,
            reasoning: 7,
        };
        assert_eq!(c.total(), 1111);
        assert_eq!(c.prompt_tokens(), 1101);
        assert_eq!(c.plus(&c).reasoning, 14);
    }
}
