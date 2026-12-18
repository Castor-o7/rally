//! `rally records` (RAL-245): the ledger's records, oldest first, as JSON lines, read a page at a
//! time from the export a backup uses.
//!
//! For a sweep over the ledger. "Merges since this morning" used to take one `rally show` per
//! story (419 reads on 2026-12-18, enough to trip the service's rate limit); the whole ledger is
//! about 35 pages of export. `--change` and `--since` are applied here, on each record, so a
//! filter can't skip one: every page from `--after` on is read.

use serde_json::{Value, json};

use crate::ledger::Change;

/// Whether `name` is a change a record can carry, such as `merge` or `new_story`: refused with the
/// known ones otherwise, so a mistyped `--change` doesn't quietly match nothing. Asked of
/// [`Change`] itself, so a new change is known without a list to keep.
pub fn known_change(name: &str) -> Result<(), String> {
    match serde_json::from_value::<Change>(json!({ "change": name })) {
        Err(error) if error.to_string().contains("unknown variant") => {
            let error = error.to_string();
            let known = error
                .split_once("expected one of ")
                .map_or("", |(_, known)| known)
                .replace('`', "");
            Err(format!("{name:?} isn't a change; the changes are: {known}"))
        }
        // Known: only its fields were missing.
        _ => Ok(()),
    }
}

/// `--since`, in milliseconds since the epoch: milliseconds as given; an RFC 3339 time with `Z` or
/// an offset, such as `2026-12-17T06:00:00-05:00` (seconds may be left out); or a span back from
/// `now_ms`, such as `90m`, `12h` or `2d`.
pub fn parse_since(text: &str, now_ms: i64) -> Result<i64, String> {
    let text = text.trim();
    let refuse = || {
        format!(
            "--since {text:?} isn't a time: give milliseconds since the epoch, an RFC 3339 time \
             such as 2026-12-17T06:00:00-05:00, or a span back from now such as 90m, 12h or 2d"
        )
    };
    if let Ok(ms) = text.parse::<i64>() {
        return Ok(ms);
    }
    if let Some(unit) = text.chars().last().filter(|c| "smhd".contains(*c)) {
        let count: i64 = text[..text.len() - 1].parse().map_err(|_| refuse())?;
        let unit_ms = match unit {
            's' => 1_000,
            'm' => 60_000,
            'h' => 3_600_000,
            _ => 86_400_000,
        };
        return count
            .checked_mul(unit_ms)
            .filter(|span| *span >= 0)
            .map(|span| now_ms - span)
            .ok_or_else(refuse);
    }
    rfc3339_ms(text).ok_or_else(refuse)
}

/// An RFC 3339 time in milliseconds since the epoch, or `None`. Fractions of a second are refused:
/// nothing here needs them.
fn rfc3339_ms(text: &str) -> Option<i64> {
    let (date, rest) = text.split_once(['T', 't', ' '])?;
    let mut date = date.split('-');
    let year: i64 = date.next()?.parse().ok()?;
    let month: u32 = date.next()?.parse().ok()?;
    let day: u32 = date.next()?.parse().ok()?;
    if date.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let (clock, offset_s) = if let Some(clock) = rest.strip_suffix(['Z', 'z']) {
        (clock, 0)
    } else {
        let at = rest.rfind(['+', '-'])?;
        let (clock, offset) = rest.split_at(at);
        let sign = if offset.starts_with('-') { -1 } else { 1 };
        let (hours, minutes) = offset[1..].split_once(':')?;
        let hours: i64 = hours.parse().ok()?;
        let minutes: i64 = minutes.parse().ok()?;
        if hours > 23 || minutes > 59 {
            return None;
        }
        (clock, sign * (hours * 3600 + minutes * 60))
    };
    let parts: Vec<&str> = clock.split(':').collect();
    if !(2..=3).contains(&parts.len()) {
        return None;
    }
    let hour: i64 = parts[0].parse().ok()?;
    let minute: i64 = parts[1].parse().ok()?;
    let second: i64 = match parts.get(2) {
        Some(second) => second.parse().ok()?,
        None => 0,
    };
    if hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let seconds =
        days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second - offset_s;
    Some(seconds * 1000)
}

/// Days from 1970-01-01 to a date in the proleptic Gregorian calendar (Howard Hinnant's
/// `days_from_civil`).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let month = i64::from(month);
    let day_of_year =
        (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// Which records to print.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Filter {
    /// Only these changes; all when empty.
    pub changes: Vec<String>,
    /// Only records at or after this time, in milliseconds since the epoch.
    pub since_ms: Option<i64>,
}

impl Filter {
    fn keeps(&self, record: &Value) -> bool {
        let change = record["body"]["change"].as_str().unwrap_or_default();
        (self.changes.is_empty() || self.changes.iter().any(|kept| kept == change))
            && self
                .since_ms
                .is_none_or(|since| record["at_ms"].as_i64().is_some_and(|at| at >= since))
    }
}

/// Reads every page of the export after `after` through `fetch`, which is given the last seq read,
/// and gives each record `filter` keeps to `emit`, as `{"seq", "hash", "record"}` with the record
/// parsed. Stops at the head the first page named, so a sweep ends even while records are added.
/// Returns how many pages were read.
pub fn sweep(
    after: u64,
    filter: &Filter,
    mut fetch: impl FnMut(u64) -> Result<Value, Box<dyn std::error::Error>>,
    mut emit: impl FnMut(Value),
) -> Result<u64, Box<dyn std::error::Error>> {
    let mut last = after;
    let mut head: Option<u64> = None;
    let mut pages = 0;
    loop {
        let page = fetch(last)?;
        pages += 1;
        let page_head = page["head"]["seq"]
            .as_u64()
            .ok_or("the export has no head")?;
        let head = *head.get_or_insert(page_head);
        let records = page["records"]
            .as_array()
            .ok_or("the export has no records")?;
        let mut advanced = false;
        for exported in records {
            let seq = exported["seq"]
                .as_u64()
                .ok_or("an exported record has no seq")?;
            if seq <= last {
                return Err(format!("the export went back, to {seq} after {last}").into());
            }
            if seq > head {
                return Ok(pages);
            }
            last = seq;
            advanced = true;
            let text = exported["record"]
                .as_str()
                .ok_or("an exported record isn't text")?;
            let record: Value = serde_json::from_str(text)
                .map_err(|error| format!("record {seq} can't be read: {error}"))?;
            if filter.keeps(&record) {
                emit(json!({"seq": seq, "hash": exported["hash"], "record": record}));
            }
        }
        if !advanced || last >= head {
            return Ok(pages);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_797_600_000_000;

    #[test]
    fn since_takes_milliseconds_rfc3339_and_spans() {
        assert_eq!(parse_since("1797600000000", NOW), Ok(NOW));
        // 2026-12-17 06:00 EST, the night summary's start.
        let morning = parse_since("2026-12-17T06:00:00-05:00", NOW).unwrap();
        assert_eq!(morning, 1_797_505_200_000);
        assert_eq!(parse_since("2026-12-17T11:00:00Z", NOW), Ok(morning));
        assert_eq!(parse_since("2026-12-17T11:00Z", NOW), Ok(morning));
        assert_eq!(parse_since("1970-01-01T00:00:00Z", NOW), Ok(0));
        assert_eq!(
            parse_since("2000-03-01T00:00:00Z", NOW),
            Ok(951_868_800_000)
        );
        assert_eq!(parse_since("90m", NOW), Ok(NOW - 90 * 60_000));
        assert_eq!(parse_since("12h", NOW), Ok(NOW - 12 * 3_600_000));
        assert_eq!(parse_since("2d", NOW), Ok(NOW - 2 * 86_400_000));
        for bad in [
            "yesterday",
            "2026-13-01T00:00Z",
            "2026-12-17T25:00Z",
            "2026-12-17T06:00",
            "-3h",
            "h",
            "",
        ] {
            let error = parse_since(bad, NOW).unwrap_err();
            assert!(error.contains("isn't a time"), "{bad:?}: {error}");
        }
    }

    #[test]
    fn a_change_is_checked_against_the_ledgers_own() {
        assert_eq!(known_change("merge"), Ok(()));
        assert_eq!(known_change("new_story"), Ok(()));
        assert_eq!(known_change("annotate"), Ok(()));
        let error = known_change("merged").unwrap_err();
        assert!(
            error.starts_with("\"merged\" isn't a change; the changes are: "),
            "{error}"
        );
        assert!(
            error.contains("merge, ") && error.contains("new_story"),
            "{error}"
        );
    }

    fn exported(seq: u64, change: &str, at_ms: i64) -> Value {
        let record = json!({
            "version": 1, "kind": "declared", "at_ms": at_ms,
            "source": {"credential": "a1"},
            "body": {"change": change, "story": "RAL-1"},
        });
        json!({"seq": seq, "hash": format!("h{seq}"), "record": record.to_string()})
    }

    /// A fake export of `total` records, `per_page` at a time, with merges at every fifth seq and
    /// each record a minute after the last; counts the pages asked for.
    fn ledger(
        total: u64,
        per_page: u64,
    ) -> impl FnMut(u64) -> Result<Value, Box<dyn std::error::Error>> {
        move |after| {
            let records: Vec<Value> = (after + 1..=total)
                .take(per_page as usize)
                .map(|seq| {
                    let change = if seq % 5 == 0 { "merge" } else { "claim" };
                    exported(seq, change, seq as i64 * 60_000)
                })
                .collect();
            Ok(json!({"head": {"seq": total, "hash": "h"}, "records": records}))
        }
    }

    #[test]
    fn a_sweep_reads_every_page_and_prints_each_record_once() {
        let mut seen = Vec::new();
        let pages = sweep(0, &Filter::default(), ledger(450, 200), |r| seen.push(r)).unwrap();
        assert_eq!(pages, 3);
        let seqs: Vec<u64> = seen.iter().map(|r| r["seq"].as_u64().unwrap()).collect();
        assert_eq!(seqs, (1..=450).collect::<Vec<_>>());
        assert_eq!(seen[0]["hash"], "h1");
        assert_eq!(
            seen[0]["record"]["body"]["change"], "claim",
            "parsed, not text"
        );
    }

    #[test]
    fn change_and_since_filter_without_skipping_a_page() {
        let filter = Filter {
            changes: vec!["merge".into()],
            since_ms: Some(301 * 60_000),
        };
        let mut seen = Vec::new();
        let pages = sweep(0, &filter, ledger(450, 200), |r| seen.push(r)).unwrap();
        assert_eq!(pages, 3, "every page is read: a filter can't skip one");
        let seqs: Vec<u64> = seen.iter().map(|r| r["seq"].as_u64().unwrap()).collect();
        assert_eq!(seqs, (305..=450).step_by(5).collect::<Vec<_>>());
    }

    #[test]
    fn after_starts_past_it_and_an_empty_tail_is_one_page() {
        let mut seen = Vec::new();
        sweep(440, &Filter::default(), ledger(450, 200), |r| seen.push(r)).unwrap();
        assert_eq!(seen.len(), 10);
        let mut none = Vec::new();
        let pages = sweep(450, &Filter::default(), ledger(450, 200), |r| none.push(r)).unwrap();
        assert_eq!((pages, none.len()), (1, 0));
    }

    /// Records added during a sweep are left for the next one: it ends at the head its first page
    /// named.
    #[test]
    fn a_sweep_stops_at_the_head_it_started_with() {
        let mut total = 300;
        let mut grows = ledger(10_000, 200);
        let fetch = |after: u64| {
            let mut page = grows(after)?;
            page["head"]["seq"] = json!(total);
            total += 200;
            Ok(page)
        };
        let mut seen = Vec::new();
        sweep(0, &Filter::default(), fetch, |r| seen.push(r)).unwrap();
        assert_eq!(seen.last().unwrap()["seq"], 300);
        assert_eq!(seen.len(), 300);
    }

    #[test]
    fn an_export_that_goes_back_is_refused() {
        let fetch = |_| {
            Ok(
                json!({"head": {"seq": 5}, "records": [exported(3, "claim", 1), exported(2, "claim", 2)]}),
            )
        };
        let error = sweep(0, &Filter::default(), fetch, |_| {}).unwrap_err();
        assert_eq!(error.to_string(), "the export went back, to 2 after 3");
    }
}
