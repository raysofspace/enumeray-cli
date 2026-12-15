use crate::collection::{validate_observation, validate_run_summary};
use crate::local::{required_id, required_string};
use crate::net::{Session, with_cursor};
use crate::{Error, Result, submission, terminal_line, transfer};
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

pub(crate) fn status(session: &Session, run_id: &str) -> Result<Value> {
    let observation = submission::request_observation(session, run_id, Method::GET, None, None)?;
    status_result(run_id, observation)
}

fn status_result(run_id: &str, observation: Value) -> Result<Value> {
    validate_observation(&observation)?;
    if observation["run_id"] != run_id {
        return Err(Error::local(
            "The observation does not match the selected service run",
        ));
    }
    Ok(json!({"run_id": run_id, "observation": observation}))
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
        let result = if run["result_ready"] == true {
            "available"
        } else if recovery["closed_at"].is_string() {
            "unavailable"
        } else {
            "pending"
        };
        writeln!(
            out,
            "{id} {name} ({share}), accepted {accepted}, execution {state}, result {result}"
        )?;
        render_recovery(out, recovery)?;
        if let Some(deadline) = run["expires_at"].as_str() {
            writeln!(out, "  Download deadline {deadline}")?;
        }
    }
    Ok(())
}

pub(crate) fn render_status(out: &mut impl Write, data: &Value) -> Result<()> {
    let run_id = required_id(data, "run_id")?;
    let observation = &data["observation"];
    writeln!(out, "Service run {run_id}")?;
    submission::render_output_inventory(out, observation)?;
    submission::render_execution_status(out, observation)?;
    render_recovery(out, &observation["recovery"])
}

fn render_recovery(out: &mut impl Write, recovery: &Value) -> Result<()> {
    if let Some(closed) = recovery["closed_at"].as_str() {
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

    #[test]
    fn service_status_validates_the_selected_run_and_renders_each_inventory_state() {
        let record: Value =
            serde_json::from_str(include_str!("../../../spec/verification/meter-run.json"))
                .unwrap();
        let run_id = required_id(&record["observation"], "run_id").unwrap();
        let mut observation = record["observation"].clone();
        let original = status_result(run_id, observation.clone()).unwrap();
        assert_eq!(
            original,
            json!({"run_id": run_id, "observation": observation})
        );
        assert!(
            status_result("550e8400-e29b-41d4-a716-446655440004", observation.clone()).is_err()
        );
        let mut invalid = observation.clone();
        invalid["result"]["entries"][0]["size"] = json!("22");
        assert!(
            matches!(status_result(run_id, invalid), Err(error) if error.code == "integrity_error")
        );

        let render = |observation: &Value| {
            let result = status_result(run_id, observation.clone()).unwrap();
            let mut out = Vec::new();
            render_status(&mut out, &result).unwrap();
            String::from_utf8(out).unwrap()
        };
        let entries = observation["result"]["entries"].as_array_mut().unwrap();
        entries.push(json!({"kind": "directory", "path": "reports"}));
        let output = render(&observation);
        assert!(output.contains(&format!("Service run {run_id}")));
        assert!(output.contains("Execution succeeded"));
        assert!(output.contains("Output file bytes allowed 1099511627776"));
        assert!(output.contains(
            "Output inventory complete\n  file exceptions.csv (22 bytes)\n  directory reports"
        ));
        assert!(output.contains("Download deadline 2027-01-10T09:00:10Z"));

        observation["result"] = json!({"complete": false, "entries": []});
        assert!(render(&observation).contains("Output inventory incomplete, empty"));

        observation["result"] = Value::Null;
        observation["state"] = json!("queued");
        observation["started_at"] = Value::Null;
        observation["finished_at"] = Value::Null;
        observation["logs_closed"] = json!(false);
        observation["expires_at"] = Value::Null;
        let output = render(&observation);
        assert!(output.contains("Output inventory pending\n  Download deadline unset"));

        observation["state"] = json!("unknown");
        observation["recovery"] = json!({"reason": "execution_or_delivery",
            "deadline": "2026-12-11T11:00:05Z", "closed_at": "2026-12-11T11:00:06Z"});
        observation["expires_at"] = json!("2026-12-16T11:00:06Z");
        let output = render(&observation);
        assert!(
            output
                .contains("Output inventory unavailable\n  Download deadline 2026-12-16T11:00:06Z")
        );
        assert!(output.contains("Recovery closed 2026-12-11T11:00:06Z"));
    }
}
