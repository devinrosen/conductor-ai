use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::*;
use crate::test_helpers::t0;

/// A text in the form of a server's key; no server has it.
fn key_text() -> String {
    format!("{KEY_PREFIX}{}", "a1".repeat(KEY_HEX_DIGITS / 2))
}

fn message<T: fmt::Debug>(result: Result<T>) -> String {
    match result {
        Err(ConductorError::InvalidInput(message) | ConductorError::Config(message)) => message,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// A server that answers every connection with `answer`, and its address.
fn answering(answer: &'static str) -> String {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let lines = BufReader::new(&stream).lines();
            let head = lines.map_while(std::result::Result::ok);
            head.take_while(|line| !line.is_empty()).for_each(drop);
            let _ = stream.write_all(answer.as_bytes());
        }
    });
    format!("http://127.0.0.1:{port}")
}

fn ask(url: &str, limit: Duration) -> std::result::Result<client::Answer, CallError> {
    let key = RemoteKey::parse(&key_text()).unwrap();
    Client { limit }.ask(url, &key, "/api/queue")
}

#[test]
fn an_address_is_https_or_a_loopback_one_and_only_a_host_and_a_port() {
    for (given, kept) in [
        ("https://studio.example", "https://studio.example"),
        ("https://studio.example/", "https://studio.example"),
        (" https://Studio.test:8443 ", "https://studio.test:8443"),
        ("https://studio.example:443", "https://studio.example"),
        ("http://127.0.0.1:3000", "http://127.0.0.1:3000"),
        ("http://127.1.2.3:3000", "http://127.1.2.3:3000"),
        ("http://localhost:3000", "http://localhost:3000"),
        ("http://[::1]:3000", "http://[::1]:3000"),
    ] {
        assert_eq!(checked_address(given).unwrap(), kept, "{given}");
    }
    for given in [
        "http://studio.example",
        "http://192.168.1.5:3000",
        "http://localhost.example",
        "http://127.0.0.1.example",
        "ftp://studio.example",
        "studio.example",
        "",
        "https://someone:secret@studio.example",
        "https://studio.example/conductor",
        "https://studio.example/?a=b",
        "https://studio.example/#a",
    ] {
        let said = message(checked_address(given));
        assert!(said.contains("https://host"), "{given}: {said}");
        assert!(!said.contains("secret"), "{said}");
    }
}

#[test]
fn a_name_is_short_and_plain_and_a_key_in_its_place_isnt_repeated() {
    for name in ["studio", "mac-mini_2.home"] {
        assert_eq!(checked_name(name).unwrap(), name);
    }
    let key = key_text();
    for name in ["", "a b", "a/b", key.as_str()] {
        assert!(checked_name(name).is_err(), "{name}");
    }
    let dir = tempfile::tempdir().unwrap();
    let said = message(find(dir.path(), &key));
    assert!(!said.contains(&key), "{said}");
}

#[test]
fn a_key_is_checked_before_it_is_sent_and_is_never_shown() {
    let text = key_text();
    let key = RemoteKey::parse(&format!("  {text}\n")).unwrap();
    assert_eq!(key.reveal(), text);
    let info = RemoteInfo {
        name: "studio".into(),
        url: "https://studio.example".into(),
        key_name: "laptop".into(),
    };
    let shown = format!("{:?}", Remote { info, key });
    assert!(shown.contains("RemoteKey(hidden)"), "{shown}");
    assert!(!shown.contains(&text), "{shown}");

    assert!(message(RemoteKey::parse(" \n")).contains("no key was given"));
    for wrong in [
        "hunter2",
        &text[..text.len() - 1],
        &text[KEY_PREFIX.len()..],
    ] {
        let said = message(RemoteKey::parse(wrong));
        assert!(!said.contains(wrong), "{said}");
    }
}

#[test]
fn a_file_that_cant_be_understood_is_refused_without_quoting_it() {
    let dir = tempfile::tempdir().unwrap();
    assert!(list(dir.path()).unwrap().remotes.is_empty());
    let path = store::path_in(dir.path());
    let key = key_text();
    for content in [
        format!("{{\"remotes\": \"{key}\"}}"),
        key.clone(),
        json!({"remotes": [{"name": "a", "url": "https://a", "key_name": "b", "key": "secret"}]})
            .to_string(),
    ] {
        crate::private_file::replace(&path, &content, "the file").unwrap();
        let said = message(list(dir.path()));
        assert!(said.contains("server-remotes.json"), "{said}");
        assert!(!said.contains(&key) && !said.contains("secret"), "{said}");
    }
}

#[test]
fn an_unknown_name_is_refused_with_the_names_there_are() {
    let dir = tempfile::tempdir().unwrap();
    let none = message(find(dir.path(), "studio"));
    assert!(none.contains("conductor server remote add"), "{none}");
    let remote = Remote {
        info: RemoteInfo {
            name: "attic".into(),
            url: "https://attic.example".into(),
            key_name: "my laptop".into(),
        },
        key: RemoteKey::parse(&key_text()).unwrap(),
    };
    store::write(dir.path(), std::slice::from_ref(&remote)).unwrap();
    let said = message(find(dir.path(), "studio"));
    assert!(said.contains("attic"), "{said}");
    assert_eq!(find(dir.path(), "attic").unwrap(), remote);
    assert_eq!(
        remote.info.revoke_command(),
        "conductor server key revoke 'my laptop'"
    );
}

#[test]
fn an_address_changed_in_the_file_to_plain_http_is_refused_before_anything_is_sent() {
    let dir = tempfile::tempdir().unwrap();
    let remote = Remote {
        info: RemoteInfo {
            name: "studio".into(),
            url: "http://studio.example".into(),
            key_name: "laptop".into(),
        },
        key: RemoteKey::parse(&key_text()).unwrap(),
    };
    store::write(dir.path(), &[remote]).unwrap();
    let said = message(find(dir.path(), "studio"));
    assert!(said.contains("only over HTTPS"), "{said}");
}

#[test]
fn a_server_that_never_answers_ends_at_the_limit() {
    // It accepts the connection and says nothing.
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let started = Instant::now();
    let error = ask(&url, Duration::from_millis(200)).unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(8));
    assert_eq!(error, CallError::NoAnswer("connection timed out".into()));
    assert_eq!(
        error.into_error("studio", &url).to_string(),
        format!(
            "studio didn't answer ({url}): connection timed out. Is it on, and its server running?"
        )
    );
}

#[test]
fn what_isnt_conductor_is_told_by_its_status_and_never_by_its_body() {
    let limit = Duration::from_secs(20);
    for (answer, expected) in [
        (
            "HTTP/1.1 200 OK\r\nContent-Length: 15\r\nConnection: close\r\n\r\n<html>BODY</h1>",
            "its answer isn't JSON",
        ),
        (
            "HTTP/1.1 200 OK\r\nContent-Length: 15\r\nConnection: close\r\n\r\n{\"text\":\"BODY\"}",
            "doesn't have the form",
        ),
        (
            "HTTP/1.1 503 BODY\r\nContent-Length: 4\r\nConnection: close\r\n\r\nBODY",
            "status 503",
        ),
        (
            "HTTP/1.1 401 BODY\r\nContent-Length: 4\r\nConnection: close\r\n\r\nBODY",
            "status 401",
        ),
        (
            "HTTP/1.1 302 Found\r\nLocation: https://BODY.example/\r\nContent-Length: 0\r\n\
             Connection: close\r\n\r\n",
            "status 302, a redirect, which isn't followed",
        ),
    ] {
        let url = answering(answer);
        let error = ask(&url, limit).unwrap_err().into_error("studio", &url);
        assert!(matches!(error, ConductorError::RemoteUnavailable(_)));
        let said = error.to_string();
        assert!(said.contains(expected), "{said}");
        assert!(!said.contains("BODY"), "{said}");
    }
}

/// An answer of `GET /api/queue` with an item in two repos and one that server can't read.
fn queue_answer() -> Value {
    let item = |repo: &str, ticket: &str, state: &str| {
        json!({
            "id": ticket,
            "detail": {
                "repo": repo, "ticket": ticket, "base_branch": "main", "state": state,
                "agent_may": {"allowed": false},
                "agent_handling": {"handling": false},
                "waiting_gate": {"step_name": "approve", "agent_may": {"allowed": false}},
                "from_a_newer_server": 1,
            },
        })
    };
    json!({
        "items": [
            item("alpha", "1", "running"),
            item("beta", "2", "pending"),
            {"id": "3", "detail": null},
        ],
        "in_flight": true,
        "runner_status": {"alive": true},
        "branch_suites": [],
    })
}

#[test]
fn an_answer_keeps_its_fields_without_those_about_agents() {
    let request = RemoteStatusRequest::default();
    let (json, rows) = view::queue_of(queue_answer(), &request, t0()).unwrap();
    let item = |repo: &str, ticket: &str, state: &str| {
        json!({
            "repo": repo, "ticket": ticket, "base_branch": "main", "state": state,
            "waiting_gate": {"step_name": "approve"},
            "from_a_newer_server": 1,
        })
    };
    // It sent no `watch_mode`, so there is none.
    assert_eq!(
        json,
        json!({
            "items": [item("alpha", "1", "running"), item("beta", "2", "pending")],
            "in_flight": true,
            "runner": {"alive": true},
        })
    );
    assert_eq!(rows.len(), 2);
}

#[test]
fn a_repo_and_a_base_narrow_an_answer_and_its_in_flight() {
    let of = |repo: Option<&str>, base: Option<&str>| {
        let request = RemoteStatusRequest {
            repos: repo.map(str::to_string).into_iter().collect(),
            base: base.map(str::to_string),
            brief: true,
            all: false,
        };
        let (json, _) = view::queue_of(queue_answer(), &request, t0()).unwrap();
        let tickets: Vec<String> = json["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["ticket"].as_str().unwrap().to_string())
            .collect();
        (tickets.join(" "), json["in_flight"].clone())
    };
    assert_eq!(of(None, None), ("alpha#1 beta#2".into(), json!(true)));
    assert_eq!(of(Some("alpha"), None), ("alpha#1".into(), json!(true)));
    assert_eq!(of(Some("beta"), None), ("beta#2".into(), json!(false)));
    assert_eq!(of(Some("gamma"), None), (String::new(), json!(false)));
    assert_eq!(of(None, Some("release/1.0")).0, "");
}

#[test]
fn an_answer_without_items_isnt_a_queue() {
    for body in [json!({}), json!([]), json!({"items": 3}), json!(null)] {
        let request = RemoteStatusRequest::default();
        assert!(view::queue_of(body, &request, t0()).is_none());
    }
}
