use std::net::SocketAddr;
use std::process::ExitCode;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::de::DeserializeOwned;
use url::Url;

use crate::api::{ADDR, Challenge, EngineState, EngineStatus, SearchResponse, StatusResponse};

const DAEMON_WAIT: Duration = Duration::from_secs(45);

pub async fn search(address: SocketAddr, query: &str, engines: Option<&str>) -> ExitCode {
    let mut url = Url::parse(&format!("http://{address}/search")).expect("daemon URL");
    url.query_pairs_mut().append_pair("q", query);
    if let Some(engines) = engines {
        url.query_pairs_mut().append_pair("engines", engines);
    }
    let response: SearchResponse = match request_daemon(&url, "search").await {
        Ok(response) => response,
        Err(line) => {
            eprintln!("{line}");
            return ExitCode::from(1);
        }
    };
    let presented = present(&response, Utc::now());
    if !presented.stdout.is_empty() {
        print!("{}", presented.stdout);
    }
    if !presented.stderr.is_empty() {
        eprint!("{}", presented.stderr);
    }
    presented.exit_code
}

pub async fn status(address: SocketAddr) -> ExitCode {
    let url = Url::parse(&format!("http://{address}/status")).expect("daemon URL");
    let response: StatusResponse = match request_daemon(&url, "status request").await {
        Ok(response) => response,
        Err(line) => {
            eprintln!("{line}");
            return ExitCode::from(1);
        }
    };
    let now = Utc::now();
    for engine in &response.engines {
        let state = engine.last_state.map_or("idle", state_name);
        let ready = deadline_text(engine.ready_at.as_deref(), now);
        println!(
            "{}: {state} ({}/{} daily){ready}",
            engine.name, engine.daily_count, engine.daily_limit
        );
    }
    for challenge in &response.challenges {
        println!("{}", challenge_line(challenge, now));
    }
    ExitCode::SUCCESS
}

/// The whole answer as one text, for a caller that has no separate error stream, such as MCP.
pub fn render(response: &SearchResponse) -> String {
    let presented = present(response, Utc::now());
    format!("{}{}", presented.stdout, presented.stderr)
}

struct Presented {
    stdout: String,
    stderr: String,
    exit_code: ExitCode,
}

fn present(response: &SearchResponse, now: DateTime<Utc>) -> Presented {
    let mut stdout = String::new();
    let mut stderr = String::new();
    for (index, result) in response.results.iter().enumerate() {
        if index > 0 {
            stdout.push('\n');
        }
        stdout.push_str(&format!(
            "{}. {}\n{}\n{}\n",
            result.position, result.title, result.url, result.content
        ));
    }
    let success = response.has_answer();
    if !stdout.is_empty() && success {
        stdout.push('\n');
    }
    for engine in &response.engines {
        let name = engine_label(engine);
        let state = state_name(engine.state);
        let daily = format!("{}/{} daily", engine.daily_count, engine.daily_limit);
        match engine.state {
            EngineState::Ok | EngineState::Empty => {
                let count = response
                    .results
                    .iter()
                    .filter(|result| result.engine == engine.name)
                    .count();
                stdout.push_str(&format!("{name}: {state} ({count} results) ({daily})\n"));
            }
            EngineState::Blocked | EngineState::Limited => {
                let ready = deadline_text(engine.ready_at.as_deref(), now);
                stderr.push_str(&format!("scour: {name}: {state} ({daily}){ready}\n"));
            }
            EngineState::ParseFailed => {
                stderr.push_str(&format!("scour: {name}: {state} ({daily})\n"));
            }
            EngineState::Error => {
                let message = engine.error.as_deref().unwrap_or("error");
                stderr.push_str(&format!("scour: {name}: {state}: {message} ({daily})\n"));
            }
        }
    }
    for challenge in &response.challenges {
        stderr.push_str(&format!("scour: {}\n", challenge_line(challenge, now)));
    }
    if !success {
        stdout.clear();
    }
    Presented {
        stdout,
        stderr,
        exit_code: if success {
            ExitCode::SUCCESS
        } else {
            ExitCode::from(1)
        },
    }
}

fn engine_label(engine: &EngineStatus) -> String {
    format!("{}@{}", engine.name, engine.method.name())
}

fn challenge_line(challenge: &Challenge, now: DateTime<Utc>) -> String {
    let deadline = deadline_text(Some(&challenge.expires_at), now);
    format!(
        "{}: challenge ({}) for a person{deadline}: {}",
        challenge.engine, challenge.kind, challenge.live_url
    )
}

fn state_name(state: EngineState) -> &'static str {
    match state {
        EngineState::Ok => "ok",
        EngineState::Empty => "empty",
        EngineState::Blocked => "blocked",
        EngineState::Limited => "limited",
        EngineState::ParseFailed => "parse_failed",
        EngineState::Error => "error",
    }
}

fn deadline_text(ready_at: Option<&str>, now: DateTime<Utc>) -> String {
    ready_at.map_or_else(String::new, |ready_at| {
        format!(" until {ready_at}{}", remaining_time(ready_at, now))
    })
}

fn remaining_time(ready_at: &str, now: DateTime<Utc>) -> String {
    let Ok(deadline) = DateTime::parse_from_rfc3339(ready_at) else {
        return String::new();
    };
    let remaining = (deadline.to_utc() - now).to_std().unwrap_or_default();
    let seconds = remaining.as_secs() + u64::from(remaining.subsec_nanos() > 0);
    if seconds < 60 {
        format!(" (in {seconds} s)")
    } else {
        format!(" (in {} min)", seconds.div_ceil(60))
    }
}

#[derive(serde::Deserialize)]
struct ApiError {
    error: String,
}

async fn request_daemon<T: DeserializeOwned>(url: &Url, action: &str) -> Result<T, String> {
    let client = crate::search::http_client_builder()
        .no_proxy()
        .build()
        .map_err(|err| format!("scour: cannot start the client: {err}"))?;
    let fallback = || format!("scour: the {action} failed");
    let response = client
        .get(url.as_str())
        .timeout(DAEMON_WAIT)
        .send()
        .await
        .map_err(|err| connect_failure_message(&err))?;
    let status = response.status().as_u16();
    let body = response.text().await.map_err(|err| {
        if err.is_timeout() {
            timeout_message()
        } else {
            fallback()
        }
    })?;
    if status != 200 {
        return Err(serde_json::from_str::<ApiError>(&body)
            .map(|error| format!("scour: {}", error.error))
            .unwrap_or_else(|_| fallback()));
    }
    serde_json::from_str(&body).map_err(|_| fallback())
}

fn connect_failure_message(err: &wreq::Error) -> String {
    // The error text includes the daemon URL, and that URL includes the query.
    if err.is_timeout() {
        timeout_message()
    } else {
        format!("scour: no daemon on {ADDR}. Start it with: scour serve")
    }
}

fn timeout_message() -> String {
    format!(
        "scour: no answer from {ADDR} in {} s",
        DAEMON_WAIT.as_secs()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{EngineStatus, ResultItem};
    use crate::engines::Method;

    #[test]
    fn partial_failure_prints_results_and_summary_to_stdout_and_block_to_stderr() {
        let response = SearchResponse {
            challenges: Vec::new(),
            query: "rust async runtime".to_string(),
            results: vec![ResultItem {
                url: "https://tokio.rs/".to_string(),
                title: "Tokio".to_string(),
                content: "An asynchronous runtime".to_string(),
                domain: None,
                engine: "bing".to_string(),
                position: 1,
            }],
            engines: vec![
                EngineStatus {
                    name: "duckduckgo".to_string(),
                    method: Method::Http,
                    state: EngineState::Blocked,
                    error: None,
                    daily_count: 1,
                    daily_limit: 200,
                    ready_at: Some("2026-01-01T00:10:00Z".to_string()),
                },
                EngineStatus {
                    name: "bing".to_string(),
                    method: Method::Http,
                    state: EngineState::Ok,
                    error: None,
                    daily_count: 1,
                    daily_limit: 200,
                    ready_at: None,
                },
            ],
        };
        let now = "2026-01-01T00:00:00Z".parse().unwrap();
        let presented = present(&response, now);
        assert_eq!(presented.exit_code, ExitCode::SUCCESS);
        assert_eq!(
            presented.stdout,
            "1. Tokio\nhttps://tokio.rs/\nAn asynchronous runtime\n\nbing@http: ok (1 results) (1/200 daily)\n"
        );
        assert_eq!(
            presented.stderr,
            "scour: duckduckgo@http: blocked (1/200 daily) until 2026-01-01T00:10:00Z (in 10 min)\n"
        );
    }

    #[test]
    fn all_resting_engines_print_only_stderr_and_exit_one() {
        let response = SearchResponse {
            challenges: Vec::new(),
            query: "rust async runtime".to_string(),
            results: Vec::new(),
            engines: vec![
                EngineStatus {
                    name: "duckduckgo".to_string(),
                    method: Method::Http,
                    state: EngineState::Blocked,
                    error: None,
                    daily_count: 1,
                    daily_limit: 200,
                    ready_at: Some("2026-01-01T00:10:00Z".to_string()),
                },
                EngineStatus {
                    name: "bing".to_string(),
                    method: Method::Http,
                    state: EngineState::Limited,
                    error: None,
                    daily_count: 6,
                    daily_limit: 200,
                    ready_at: Some("2026-01-01T00:00:45Z".to_string()),
                },
            ],
        };
        let now = "2026-01-01T00:00:00Z".parse().unwrap();
        let presented = present(&response, now);
        assert_eq!(presented.exit_code, ExitCode::from(1));
        assert!(presented.stdout.is_empty());
        assert_eq!(
            presented.stderr,
            concat!(
                "scour: duckduckgo@http: blocked (1/200 daily) until 2026-01-01T00:10:00Z (in 10 min)\n",
                "scour: bing@http: limited (6/200 daily) until 2026-01-01T00:00:45Z (in 45 s)\n",
            )
        );
    }

    #[test]
    fn engine_error_does_not_look_like_ok_or_empty() {
        let response = SearchResponse {
            challenges: Vec::new(),
            query: "x".to_string(),
            results: Vec::new(),
            engines: vec![EngineStatus {
                name: "bing".to_string(),
                method: Method::Http,
                state: EngineState::Error,
                error: Some("cannot connect to www.bing.com".to_string()),
                daily_count: 1,
                daily_limit: 200,
                ready_at: None,
            }],
        };
        let presented = present(&response, Utc::now());
        assert_eq!(presented.exit_code, ExitCode::from(1));
        assert!(presented.stdout.is_empty());
        assert_eq!(
            presented.stderr,
            "scour: bing@http: error: cannot connect to www.bing.com (1/200 daily)\n"
        );
        assert!(!presented.stderr.contains("ok"));
        assert!(!presented.stderr.contains("empty"));
    }

    #[test]
    fn blocked_and_parse_failed_answers_fail_and_print_the_state() {
        for (state, name) in [
            (EngineState::Blocked, "blocked"),
            (EngineState::ParseFailed, "parse_failed"),
        ] {
            let response = SearchResponse {
                challenges: Vec::new(),
                query: "x".to_string(),
                results: Vec::new(),
                engines: vec![EngineStatus {
                    name: "duckduckgo".to_string(),
                    method: Method::Http,
                    state,
                    error: None,
                    daily_count: 1,
                    daily_limit: 200,
                    ready_at: None,
                }],
            };
            let presented = present(&response, Utc::now());
            assert_eq!(presented.exit_code, ExitCode::from(1), "{name}");
            assert!(presented.stdout.is_empty(), "{name}");
            assert!(
                presented
                    .stderr
                    .starts_with(&format!("scour: duckduckgo@http: {name}")),
                "{}",
                presented.stderr
            );
            assert!(!presented.stderr.contains("empty"), "{name}");
            assert!(!presented.stderr.contains(" ok"), "{name}");
        }
    }

    #[test]
    fn blocked_answer_formats_countdown_using_rounded_seconds() {
        let ready_at = "2026-01-01T00:01:01Z";
        let deadline = ready_at.parse::<DateTime<Utc>>().expect("valid deadline");
        let response = SearchResponse {
            challenges: Vec::new(),
            query: "x".to_string(),
            results: Vec::new(),
            engines: vec![EngineStatus {
                name: "duckduckgo".to_string(),
                method: Method::Http,
                state: EngineState::Blocked,
                error: None,
                daily_count: 1,
                daily_limit: 200,
                ready_at: Some(ready_at.to_string()),
            }],
        };

        for (milliseconds, countdown) in [
            (58_001, "59 s"),
            (59_000, "59 s"),
            (59_001, "1 min"),
            (60_000, "1 min"),
            (61_000, "2 min"),
        ] {
            let now = deadline - chrono::TimeDelta::milliseconds(milliseconds);
            let presented = present(&response, now);
            assert_eq!(
                presented.stderr,
                format!(
                    "scour: duckduckgo@http: blocked (1/200 daily) until {ready_at} (in {countdown})\n"
                ),
                "{milliseconds} ms remaining"
            );
        }
    }

    #[test]
    fn empty_answer_prints_empty_not_ok() {
        let response = SearchResponse {
            challenges: Vec::new(),
            query: "x".to_string(),
            results: Vec::new(),
            engines: vec![EngineStatus {
                name: "bing".to_string(),
                method: Method::Http,
                state: EngineState::Empty,
                error: None,
                daily_count: 1,
                daily_limit: 200,
                ready_at: None,
            }],
        };
        let presented = present(&response, Utc::now());
        assert_eq!(presented.exit_code, ExitCode::SUCCESS);
        assert!(presented.stderr.is_empty());
        assert_eq!(
            presented.stdout,
            "bing@http: empty (0 results) (1/200 daily)\n"
        );
    }

    #[test]
    fn each_enabled_engine_gets_a_summary_line() {
        let response = SearchResponse {
            challenges: Vec::new(),
            query: "x".to_string(),
            results: vec![
                ResultItem {
                    url: "https://one.example/".to_string(),
                    title: "One".to_string(),
                    content: String::new(),
                    domain: None,
                    engine: "duckduckgo".to_string(),
                    position: 1,
                },
                ResultItem {
                    url: "https://two.example/".to_string(),
                    title: "Two".to_string(),
                    content: String::new(),
                    domain: None,
                    engine: "bing".to_string(),
                    position: 2,
                },
            ],
            engines: vec![
                EngineStatus {
                    name: "duckduckgo".to_string(),
                    method: Method::Http,
                    state: EngineState::Ok,
                    error: None,
                    daily_count: 1,
                    daily_limit: 200,
                    ready_at: None,
                },
                EngineStatus {
                    name: "bing".to_string(),
                    method: Method::Http,
                    state: EngineState::Ok,
                    error: None,
                    daily_count: 1,
                    daily_limit: 200,
                    ready_at: None,
                },
            ],
        };
        let presented = present(&response, Utc::now());
        assert_eq!(presented.exit_code, ExitCode::SUCCESS);
        assert!(
            presented
                .stdout
                .contains("duckduckgo@http: ok (1 results) (1/200 daily)\n")
        );
        assert!(
            presented
                .stdout
                .contains("bing@http: ok (1 results) (1/200 daily)\n")
        );
        assert!(presented.stderr.is_empty());
    }

    #[tokio::test]
    async fn closed_loopback_port_tells_the_person_to_start_the_daemon() {
        // Keep the port reserved so another test cannot listen on it.
        let socket = tokio::net::TcpSocket::new_v4().expect("socket");
        socket
            .bind((std::net::Ipv4Addr::LOCALHOST, 0).into())
            .expect("bind");
        let address = socket.local_addr().expect("addr");
        let endpoint = Url::parse(&format!("http://{address}/search?q=x")).unwrap();
        let err = request_daemon::<SearchResponse>(&endpoint, "search")
            .await
            .expect_err("closed port");
        assert_eq!(
            err,
            "scour: no daemon on 127.0.0.1:7268. Start it with: scour serve"
        );
    }
}
