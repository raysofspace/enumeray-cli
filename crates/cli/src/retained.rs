use crate::collection::validate_run_summary;
use crate::local::{required_id, required_string};
use crate::net::{Session, with_cursor};
use crate::{Error, Result, terminal_line, transfer};
use reqwest::Method;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::io::Write;

pub(crate) fn list(session: &Session) -> Result<Value> {
    let runs = pages(|path| {
        transfer::Retry::default().run(|| session.request(Method::GET, path).json(&[200]))
    })?;
    Ok(json!({"runs": runs}))
}

fn pages(mut fetch: impl FnMut(&str) -> Result<Value>) -> Result<Vec<Value>> {
    const ENDPOINT: &str = "/runs";
    'snapshot: for attempt in 0..3 {
        let mut path = ENDPOINT.to_owned();
        let mut runs = Vec::new();
        let mut ids = BTreeSet::new();
        let mut cursors = BTreeSet::new();
        loop {
            let page = match fetch(&path) {
                Err(error) if error.code == "cursor_expired" && attempt < 2 => continue 'snapshot,
                page => page?,
            };
            let mut page = match page {
                Value::Object(object) if object.len() == 2 => object,
                _ => {
                    return Err(Error::local(
                        "The service returned an invalid retained run page",
                    ));
                }
            };
            let items = match page.remove("items") {
                Some(Value::Array(items)) if items.len() <= 100 => items,
                _ => {
                    return Err(Error::local(
                        "The service returned an invalid retained run page",
                    ));
                }
            };
            for item in items {
                validate_run_summary(&item)?;
                if ids.insert(required_id(&item, "run_id")?.to_owned()) {
                    runs.push(item);
                }
            }
            match page.remove("next_cursor") {
                Some(Value::Null) => return Ok(runs),
                Some(Value::String(cursor)) if cursors.insert(cursor.clone()) => {
                    path = with_cursor(ENDPOINT, &cursor)?;
                }
                _ => {
                    return Err(Error::local(
                        "The service returned an invalid retained run continuation",
                    ));
                }
            }
        }
    }
    unreachable!("The last listing attempt returns the cursor error")
}

pub(crate) fn render_list(out: &mut impl Write, data: &Value) -> Result<()> {
    let runs = data["runs"].as_array().ok_or_else(Error::corruption)?;
    if runs.is_empty() {
        writeln!(out, "No retained runs.")?;
    }
    for run in runs {
        let id = required_id(run, "run_id")?;
        let name = terminal_line(required_string(run, "share_name")?);
        let share = required_string(run, "share")?;
        let accepted = required_string(run, "accepted_at")?;
        let state = required_string(run, "state")?;
        let recovery = &run["recovery"];
        let closed = recovery["closed_at"].as_str();
        let result = if run["result_ready"] == true {
            "available"
        } else if closed.is_some() {
            "unavailable"
        } else {
            "pending"
        };
        writeln!(
            out,
            "{id} {name} ({share}), accepted {accepted}, execution {state}, result {result}"
        )?;
        if let Some(closed) = closed {
            writeln!(out, "  Recovery closed {closed}")?;
            if recovery["reason"] == "worker_unavailable" {
                writeln!(
                    out,
                    "  Cancelled before launch because the pinned version stayed unavailable"
                )?;
            }
        } else if let Some(deadline) = recovery["deadline"].as_str() {
            writeln!(out, "  Recovery deadline {deadline}")?;
            if recovery["reason"] == "worker_unavailable" {
                writeln!(
                    out,
                    "  Waiting for the pinned version to become available on the worker"
                )?;
            }
        }
        if let Some(deadline) = run["expires_at"].as_str() {
            writeln!(out, "  Download deadline {deadline}")?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(number: u8) -> Value {
        json!({
            "run_id": format!("550e8400-e29b-41d4-a716-4466554400{number:02}"),
            "share": "sh_0123456789abcdef0123456789abcdef",
            "share_name": "Meter readings",
            "version_id": "550e8400-e29b-41d4-a716-446655440099",
            "accepted_at": "2026-12-11T09:00:05Z",
            "state": "queued",
            "result_ready": false,
            "recovery": null,
            "expires_at": null,
        })
    }

    #[test]
    fn run_listing_advances_empty_pages_in_service_order_and_restarts_expired_snapshots() {
        let newest = summary(2);
        let oldest = summary(1);
        let mut calls = [
            (
                "/runs",
                Ok(json!({"items": [summary(3)], "next_cursor": "stale"})),
            ),
            (
                "/runs?cursor=stale",
                Err(Error::new(1, "cursor_expired", "Snapshot expired")),
            ),
            (
                "/runs",
                Ok(json!({"items": [&newest], "next_cursor": "page two"})),
            ),
            (
                "/runs?cursor=page+two",
                Ok(json!({"items": [], "next_cursor": "last"})),
            ),
            (
                "/runs?cursor=last",
                Ok(json!({"items": [&newest, &oldest], "next_cursor": null})),
            ),
        ]
        .into_iter();
        let listed = pages(|path| {
            let (expected, result) = calls.next().expect("unexpected listing request");
            assert_eq!(path, expected);
            result
        })
        .unwrap();
        assert_eq!(listed, [newest, oldest]);
        assert!(calls.next().is_none());
    }

    #[test]
    fn retained_listing_requires_exact_metadata_and_utc_recovery_fields() {
        let mut run = summary(1);
        run["recovery"] = json!({"reason": "worker_unavailable",
            "deadline": "2026-12-11T11:00:05Z", "closed_at": null});
        validate_run_summary(&run).unwrap();
        let mut malformed = run.clone();
        malformed["recovery"]["deadline"] = json!("2026-12-11T11:00:05+00:00");
        assert!(validate_run_summary(&malformed).is_err());
        malformed = run.clone();
        malformed.as_object_mut().unwrap().remove("expires_at");
        assert!(validate_run_summary(&malformed).is_err());
        run["entries"] = json!([]);
        assert!(validate_run_summary(&run).is_err());
        assert!(pages(|_| Ok(json!({"items": [], "next_cursor": "same"}))).is_err());
    }

    #[test]
    fn retained_listing_renders_result_and_worker_outage_disposition() {
        let mut open = summary(2);
        open["share_name"] = json!("Meter\u{202e}Readings");
        open["recovery"] = json!({"reason": "worker_unavailable",
            "deadline": "2026-12-11T11:00:05Z", "closed_at": null});
        let mut closed = summary(1);
        closed["state"] = json!("cancelled");
        closed["result_ready"] = json!(true);
        closed["recovery"] = json!({"reason": "worker_unavailable",
            "deadline": "2026-12-11T11:00:05Z", "closed_at": "2026-12-11T11:00:06Z"});
        closed["expires_at"] = json!("2026-12-16T11:00:06Z");

        let mut human = Vec::new();
        render_list(&mut human, &json!({"runs": [&open, &closed]})).unwrap();
        let human = String::from_utf8(human).unwrap();
        assert!(human.contains("Meter\\u{202e}Readings"));
        assert!(human.contains("accepted 2026-12-11T09:00:05Z, execution queued, result pending"));
        assert!(human.contains("Recovery deadline 2026-12-11T11:00:05Z"));
        assert!(human.contains("Waiting for the pinned version to become available on the worker"));
        assert!(human.contains("execution cancelled, result available"));
        assert!(
            human.contains("Cancelled before launch because the pinned version stayed unavailable")
        );
        assert!(human.contains("Download deadline 2026-12-16T11:00:06Z"));
        let empty = pages(|_| Ok(json!({"items": [], "next_cursor": null}))).unwrap();
        assert!(empty.is_empty());
    }
}
