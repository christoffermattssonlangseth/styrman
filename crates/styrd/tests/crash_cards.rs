//! Crash cards over the phone API: the phone's MetricKit crash report becomes one
//! card for the owner, Done hides it until that place crashes again, and nobody
//! else sees it. The daemon's own home folder, so the Mac's real crash reports
//! are not read.

#![allow(dead_code)]
mod common;
use common::*;

use serde_json::{Value, json};
use styr_core::event::now_ms;

fn crash(pid: i64) -> Value {
    json!({
        "crashDiagnostics": [{
            "diagnosticMetaData": {"exceptionType": 1, "signal": 11, "pid": pid, "osVersion": "iPhone OS 27.2 (24B119)"},
            "callStackTree": {"callStackPerThread": true, "callStacks": [{"threadAttributed": true, "callStackRootFrames": [{
                "binaryName": "Styrman", "binaryUUID": "AAAA-1", "offsetIntoBinaryTextSegment": 4096, "address": 4_295_971_200u64,
                "subFrames": [{"binaryName": "SwiftUI", "binaryUUID": "BBBB", "offsetIntoBinaryTextSegment": 12, "address": 99}]
            }]}]}
        }]
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_phone_crash_is_one_card_for_the_owner() {
    let d = Daemon::start().await;
    let (ws, token) = paired_phone(&d).await;
    let base = http_base(&ws);
    let http = reqwest::Client::new();
    let diag = d.paths.data_dir.join("diagnostics");
    std::fs::create_dir_all(&diag).unwrap();
    let now = now_ms();
    std::fs::write(diag.join(format!("{}-PHONE.json", now - 5_000)), crash(1).to_string()).unwrap();
    std::fs::write(diag.join(format!("{}-PHONE.json", now - 1_000)), crash(2).to_string()).unwrap();

    let list = |token: Option<String>| {
        let http = http.clone();
        let base = base.clone();
        async move {
            let mut r = http.get(format!("{base}/v1/crashes"));
            if let Some(t) = token {
                r = r.bearer_auth(t);
            }
            r.send().await.unwrap()
        }
    };
    assert_eq!(list(None).await.status(), 401, "not without pairing");
    let r = list(Some(token.clone())).await;
    assert_eq!(r.status(), 200);
    let body: Value = r.json().await.unwrap();
    let cards = body["cards"].as_array().unwrap();
    assert_eq!(cards.len(), 1, "two crashes at one place: {body}");
    let card = &cards[0];
    assert_eq!(card["app"], "iPhone");
    assert_eq!(card["count"], 2);
    assert_eq!(card["place"], "Styrman + 0x1000");
    assert!(card["reason"].as_str().unwrap().starts_with("EXC_BAD_ACCESS (SIGSEGV)"));
    assert!(card["unsymbolicated"].as_str().unwrap().contains("No symbols"));
    let key = card["key"].as_str().unwrap().to_owned();

    let done = http
        .post(format!("{base}/v1/crashes/{key}/done"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(done.status(), 200);
    let body: Value = list(Some(token.clone())).await.json().await.unwrap();
    assert!(body["cards"].as_array().unwrap().is_empty(), "Done hides it");

    let unknown = http
        .post(format!("{base}/v1/crashes/ffff/fix"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(unknown.status(), 400, "no helper for a crash that isn't there");

    // It crashes there again: the card is back, with all three.
    std::fs::write(diag.join(format!("{}-PHONE.json", now_ms())), crash(3).to_string()).unwrap();
    let body: Value = list(Some(token)).await.json().await.unwrap();
    assert_eq!(body["cards"][0]["count"], 3, "{body}");
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_team_member_sees_no_crash_and_can_start_no_fix() {
    use styr_core::ipc::{Request, Response};
    let d = Daemon::start().await;
    let diag = d.paths.data_dir.join("diagnostics");
    std::fs::create_dir_all(&diag).unwrap();
    std::fs::write(diag.join(format!("{}-PHONE.json", now_ms() - 1_000)), crash(1).to_string()).unwrap();
    let mut people = vec![];
    for (name, role) in [("Owner", "owner"), ("Ann", "member")] {
        let Response::PersonAdded { person } = d
            .call(Request::AddPerson {
                name: name.into(),
                role: role.into(),
            })
            .await
        else {
            panic!("expected a person");
        };
        people.push(person.id);
    }
    d.call(Request::SetTeamMode {
        mode: "team".into(),
    })
    .await;
    let mut tokens = vec![];
    for person in &people {
        let Response::Pairing { code, urls, .. } = d
            .call(Request::CreatePairingFor {
                person: person.clone(),
            })
            .await
        else {
            panic!("expected a pairing");
        };
        let phone: styr_core::phone::PairResponse = pair(&d, &http_base(&urls[0]), &code)
            .await
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        tokens.push((http_base(&urls[0]), phone.token));
    }
    let http = reqwest::Client::new();
    let (base, owner) = &tokens[0];
    let body: Value = http
        .get(format!("{base}/v1/crashes"))
        .bearer_auth(owner)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let key = body["cards"][0]["key"].as_str().expect("the owner's card").to_owned();

    let (base, ann) = &tokens[1];
    let list = http.get(format!("{base}/v1/crashes")).bearer_auth(ann).send().await.unwrap();
    assert_eq!(list.status(), 403, "a member doesn't see the stack");
    for what in ["fix", "done"] {
        let r = http
            .post(format!("{base}/v1/crashes/{key}/{what}"))
            .bearer_auth(ann)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 403, "{what} is the owner's");
    }
    // Ann's tries changed nothing: the owner's card is still there.
    let body: Value = http
        .get(format!("{base}/v1/crashes"))
        .bearer_auth(owner)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["cards"][0]["key"], key.as_str());
    d.stop().await;
}
