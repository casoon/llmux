use super::*;

    // Fixture für die forced-model-Validierung (#25): lokales + Cloud-Modelle mit
    // unterschiedlichen Fähigkeiten/Kontextgrößen, alle Provider ohne Auth (ready).
    const FORCE_YAML: &str = r#"
server: { host: "127.0.0.1", port: 0 }
providers:
  local_p: { enabled: true, base_url: "http://localhost/v1", local: true }
  cloud_p: { enabled: true, base_url: "https://example.com/v1" }
models:
  - { provider: local_p, model: "local-small", tier: 1, context: 8000, supports_tools: false, input_per_mtok: 0.0, output_per_mtok: 0.0 }
  - { provider: cloud_p, model: "no-tools",     tier: 2, context: 8000, supports_tools: false, input_per_mtok: 0.1, output_per_mtok: 0.1 }
  - { provider: cloud_p, model: "cloud-big",    tier: 5, context: 8000, supports_tools: true,  input_per_mtok: 1.0, output_per_mtok: 1.0 }
  - { provider: cloud_p, model: "small-ctx",    tier: 1, context: 1000, supports_tools: true,  input_per_mtok: 0.1, output_per_mtok: 0.1 }
classification:
  simple_text:       { min_tier: 1, expected_output_ratio: 1.0 }
  summarize:         { min_tier: 1 }
  code_review:       { min_tier: 3 }
  architecture:      { min_tier: 4 }
  private_sensitive: { min_tier: 1, local_only: true, expected_output_ratio: 1.0 }
projects:
  secure: { local_only: true }
"#;

    fn force_state() -> AppState {
        let cfg: Config = serde_yaml::from_str(FORCE_YAML).expect("fixture parses");
        AppState {
            cfg,
            http: reqwest::Client::new(),
            store: Store::open(":memory:").unwrap(),
            sessions: SessionStore::default(),
            skill_sessions: crate::skills::SkillSessionStore::default(),
            breakers: router::CircuitBreaker::default(),
        }
    }

    // Demo: der eingebaute Echo-Provider beantwortet Requests grün (200, allowed) ohne
    // jeden Netzwerkaufruf und wird als Erfolg geloggt.
    #[tokio::test]
    async fn echo_provider_answers_green_without_network() {
        let yaml = r#"
server: { host: "127.0.0.1", port: 0 }
auth: { llmux_key: "" }
providers:
  echo: { enabled: true, kind: echo, local: true, base_url: "echo://local" }
models:
  - { provider: echo, model: "echo-1", tier: 1, context: 100000, supports_tools: true, input_per_mtok: 0.0, output_per_mtok: 0.0 }
classification:
  simple_text:       { min_tier: 1, expected_output_ratio: 1.0 }
  summarize:         { min_tier: 1 }
  code_review:       { min_tier: 1 }
  architecture:      { min_tier: 1 }
  private_sensitive: { min_tier: 1 }
"#;
        let cfg: Config = serde_yaml::from_str(yaml).unwrap();
        let store = Store::open(":memory:").unwrap();
        let state = Arc::new(AppState { cfg, http: reqwest::Client::new(), store, sessions: SessionStore::default(), skill_sessions: crate::skills::SkillSessionStore::default(), breakers: router::CircuitBreaker::default() });
        let app = build_router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let client = reqwest::Client::new();
        let base = format!("http://{addr}");
        let resp = client
            .post(format!("{base}/v1/chat/completions"))
            .json(&json!({ "messages": [{ "role": "user", "content": "hello demo" }] }))
            .send().await.unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.headers().get("x-llmux-echo").map(|v| v.to_str().unwrap()), Some("1"));
        let v: Value = resp.json().await.unwrap();
        assert_eq!(v["model"], "echo-1");
        assert_eq!(v["choices"][0]["finish_reason"], "stop");
        assert!(v["choices"][0]["message"]["content"].as_str().unwrap().contains("echo provider"));
        assert!(v["usage"]["completion_tokens"].as_u64().unwrap() > 0);

        // Als grüne (allowed) Route geloggt.
        let rq: Value = client
            .get(format!("{base}/api/stats/requests?limit=1"))
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(rq["requests"][0]["result"], "allowed");
        assert_eq!(rq["requests"][0]["status"], 200);
        assert_eq!(rq["requests"][0]["model"], "echo-1");
    }

    // #20: Das eingebettete Dashboard wird als Fallback ausgeliefert, ohne die API-/
    // Proxy-Routen zu verdrängen (/healthz, /api/* behalten Vorrang).
    #[tokio::test]
    async fn embedded_dashboard_serves_without_shadowing_api_routes() {
        let app = build_router(Arc::new(force_state()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let client = reqwest::Client::new();
        let base = format!("http://{addr}");

        // Routen-Vorrang: /healthz und die offene Stats-API bleiben erreichbar.
        let health = client.get(format!("{base}/healthz")).send().await.unwrap();
        assert_eq!(health.status(), 200);
        assert_eq!(health.text().await.unwrap(), "ok");
        assert_eq!(
            client.get(format!("{base}/api/stats/overview")).send().await.unwrap().status(),
            200
        );

        // Fallback: `/` liefert HTML (echtes Dashboard oder "not built"-Platzhalter).
        let root = client.get(format!("{base}/")).send().await.unwrap();
        assert_eq!(root.status(), 200);
        assert!(root
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("text/html"));

        // Fehlende Asset-Datei -> 404 (kein Index-Fallback für Dateien mit Endung).
        assert_eq!(
            client.get(format!("{base}/_astro/does-not-exist.js")).send().await.unwrap().status(),
            404
        );
    }

    // #15: Die Pipeline ist eine geordnete Plugin-Liste — ein zusätzliches Plugin wird
    // allein durch Eintrag in die Liste eingehängt. `pre` läuft vorwärts (der erste Halt
    // stoppt die Kette), `post` rückwärts.
    #[test]
    fn plugin_pipeline_runs_pre_forward_post_reverse_and_halts() {
        use std::sync::Mutex as StdMutex;

        struct Rec {
            tag: char,
            halt: bool,
            log: Arc<StdMutex<Vec<String>>>,
        }
        impl Plugin for Rec {
            fn pre(&self, _ctx: &PluginCtx) -> Option<Response> {
                self.log.lock().unwrap().push(format!("pre:{}", self.tag));
                self.halt.then(|| StatusCode::OK.into_response())
            }
            fn post(&self, _ctx: &PluginCtx, _out: &PluginOutcome) {
                self.log.lock().unwrap().push(format!("post:{}", self.tag));
            }
        }

        let log = Arc::new(StdMutex::new(Vec::new()));
        let mk = |tag, halt| Box::new(Rec { tag, halt, log: log.clone() }) as Box<dyn Plugin>;
        let pipeline = PluginPipeline {
            plugins: vec![mk('a', false), mk('b', true), mk('c', false)],
        };

        let st = force_state();
        let entry = st.cfg.models[0].clone();
        let none: Option<String> = None;
        let ctx = PluginCtx {
            state: &st,
            entry: &entry,
            task_key: "simple_text",
            tool: "t",
            session: &none,
            project: &none,
            skill: &none,
            tier: 1,
            pressure: 0.0,
            forced: false,
            tools_expected: false,
            expected_output: 0,
            input_tokens: 0,
            cached_prefix_tokens: 0,
            max_cost: None,
            cache_key: None,
            semantic: None,
            is_stream: false,
            started: Instant::now(),
        };

        // pre stoppt bei 'b' (Halt) — 'c'.pre läuft nicht mehr.
        assert!(pipeline.run_pre(&ctx).is_some());

        let out = PluginOutcome {
            status: 200,
            used_fallback: false,
            degraded: false,
            estimated_tokens: 0,
            prompt_tokens: 0,
            completion_tokens: 0,
            estimated_cost_usd: 0.0,
            real_cost_usd: 0.0,
            attempts: 0,
            attempt_trail: None,
            stop_reason: None,
            error: None,
            tool_call_present: false,
            body: None,
        };
        pipeline.run_post(&ctx, &out);

        let seq = log.lock().unwrap().clone();
        assert_eq!(seq, vec!["pre:a", "pre:b", "post:c", "post:b", "post:a"]);
    }

    #[test]
    fn forced_cloud_model_rejected_for_private_sensitive() {
        let st = force_state();
        let err = build_plan(&st, &Some("cloud-big".into()), "private_sensitive", false, &[], 100, 0, &None, &None, Profile::Balanced)
            .unwrap_err();
        assert_eq!(err.0, StatusCode::FORBIDDEN, "got: {err:?}");
    }

    #[test]
    fn forced_model_without_tool_support_rejected_when_tools_required() {
        let st = force_state();
        let err = build_plan(&st, &Some("no-tools".into()), "simple_text", true, &[], 100, 0, &None, &None, Profile::Balanced)
            .unwrap_err();
        assert_eq!(err.0, StatusCode::BAD_REQUEST, "got: {err:?}");
    }

    #[test]
    fn forced_model_with_insufficient_context_rejected() {
        let st = force_state();
        // 100k Input + 100k erwarteter Output passt nicht in 1k-Kontext.
        let err = build_plan(&st, &Some("small-ctx".into()), "simple_text", false, &[], 100_000, 0, &None, &None, Profile::Balanced)
            .unwrap_err();
        assert_eq!(err.0, StatusCode::BAD_REQUEST, "got: {err:?}");
    }

    #[test]
    fn forced_valid_model_passes_constraints() {
        let st = force_state();
        let plan = build_plan(&st, &Some("cloud-big".into()), "simple_text", false, &[], 100, 0, &None, &None, Profile::Balanced)
            .expect("gültiges erzwungenes Modell wird akzeptiert");
        assert_eq!(plan.chain.len(), 1);
        assert_eq!(plan.chain[0].model, "cloud-big");
        assert_eq!(plan.project, None);
    }

    #[test]
    fn project_local_only_routes_dynamic_selection_to_local() {
        let st = force_state();
        // Projekt 'secure' erzwingt local_only -> simple_text geht an local-small,
        // und der Projektname landet im Plan (Logging-Metadaten, #33).
        let plan = build_plan(&st, &None, "simple_text", false, &[], 100, 0, &None, &Some("secure".into()), Profile::Balanced)
            .expect("local_only-Projekt hat einen gültigen lokalen Kandidaten");
        assert!(st.cfg.provider_is_local(&plan.chain[0].provider));
        assert_eq!(plan.chain[0].model, "local-small");
        assert_eq!(plan.project.as_deref(), Some("secure"));
    }

    #[test]
    fn forced_cloud_model_rejected_by_project_local_only() {
        let st = force_state();
        // Erzwungenes Cloud-Modell unter local_only-Projekt -> abgelehnt (#33/#25).
        let err = build_plan(&st, &Some("cloud-big".into()), "simple_text", false, &[], 100, 0, &None, &Some("secure".into()), Profile::Balanced)
            .unwrap_err();
        assert_eq!(err.0, StatusCode::FORBIDDEN, "got: {err:?}");
    }

    #[test]
    fn backoff_grows_and_is_capped() {
        let cfg = RetryConfig { max_retries: 5, backoff_initial_ms: 500, backoff_max_ms: 8000 };
        // attempt 0: base 500ms, ±20 % Jitter.
        let b0 = backoff_ms(&cfg, 0);
        assert!((400..=600).contains(&b0), "attempt 0 außerhalb Jitter-Band: {b0}");
        // Hohe attempt: base auf backoff_max_ms gedeckelt, Jitter darum.
        let capped = backoff_ms(&cfg, 20);
        assert!(capped >= (8000.0 * 0.8) as u64, "untere Jitter-Grenze verletzt: {capped}");
        assert!(capped <= (8000.0 * 1.2) as u64, "Deckel verletzt: {capped}");
    }

    // #22: Ein großer statischer System-Prefix voller Architektur-Keywords darf den
    // task_type nicht verzerren — klassifiziert wird die kurze User-Aufgabe.
    #[test]
    fn classifies_by_latest_user_message_not_system_prefix() {
        let body = json!({
            "messages": [
                { "role": "system", "content": "You are an expert in software architecture, \
                  database schema design, scalability and security trade-offs. Tools available: ..." },
                { "role": "user", "content": "fix the bug in this function" }
            ]
        });
        let user_text = extract_user_text(&body, 1);
        assert_eq!(classifier::classify(&user_text), classifier::TaskType::CodeReview);
        // Über die gesamte Payload würde fälschlich Architecture gewinnen.
        assert_eq!(
            classifier::classify(&extract_user_text(&body, 99)),
            classifier::TaskType::CodeReview
        );
    }

    #[test]
    fn extract_user_text_respects_message_count() {
        let body = json!({
            "messages": [
                { "role": "user", "content": "first" },
                { "role": "assistant", "content": "reply" },
                { "role": "user", "content": "second" }
            ]
        });
        assert_eq!(extract_user_text(&body, 1).trim(), "second");
        let two = extract_user_text(&body, 2);
        assert!(two.contains("first") && two.contains("second"));
    }

    #[test]
    fn constant_time_eq_matches_semantics() {
        assert!(constant_time_eq(b"secret-key", b"secret-key"));
        assert!(!constant_time_eq(b"secret-key", b"secret-keX"));
        assert!(!constant_time_eq(b"short", b"longer-key"));
        assert!(constant_time_eq(b"", b""));
    }

    /// Stats-API (#18): Overview liefert DB-Kennzahlen + Budget-Felder, der
    /// Requests-Feed listet die jüngsten Zeilen (neueste zuerst). Auth wird wie
    /// beim Proxy über den llmux_key erzwungen.
    #[tokio::test]
    async fn stats_api_reports_overview_and_recent_requests_with_auth() {
        let yaml = r#"
server: { host: "127.0.0.1", port: 0 }
auth: { llmux_key: "secret" }
providers:
  p: { enabled: true, base_url: "http://localhost/v1" }
models:
  - { provider: p, model: "m1", tier: 1, context: 8000, supports_tools: true, input_per_mtok: 0.0, output_per_mtok: 0.0 }
classification:
  simple_text:       { min_tier: 1 }
  summarize:         { min_tier: 1 }
  code_review:       { min_tier: 1 }
  architecture:      { min_tier: 1 }
  private_sensitive: { min_tier: 1 }
"#;
        let cfg: Config = serde_yaml::from_str(yaml).unwrap();
        let store = Store::open(":memory:").unwrap();
        // Drei Logzeilen: Erfolg, Cache-Treffer, Provider-Fehler.
        store.insert(&RequestLog { tool: "aider".into(), task_type: "simple_text".into(), model: "m1".into(), provider: "p".into(), tier: 1, prompt_tokens: 10, completion_tokens: 5, real_cost_usd: 0.01, latency_ms: 100, status: 200, ..Default::default() }).unwrap();
        store.insert(&RequestLog { tool: "aider".into(), task_type: "simple_text".into(), model: "m1".into(), provider: "p".into(), tier: 1, latency_ms: 5, status: 200, cache_hit: true, ..Default::default() }).unwrap();
        store.insert(&RequestLog { tool: "aider".into(), task_type: "simple_text".into(), status: 502, error: Some("boom".into()), ..Default::default() }).unwrap();

        let state = Arc::new(AppState { cfg, http: reqwest::Client::new(), store, sessions: SessionStore::default(), skill_sessions: crate::skills::SkillSessionStore::default(), breakers: router::CircuitBreaker::default() });
        let app = build_router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let client = reqwest::Client::new();
        let base = format!("http://{addr}");

        // Read-only Stats-API ist offen (lokale Instanz, #19) — auch ohne Key 200.
        let unauth = client.get(format!("{base}/api/stats/overview")).send().await.unwrap();
        assert_eq!(unauth.status(), 200);

        // Overview mit erwarteten Feldern (Key optional, wird ignoriert).
        let ov: Value = client
            .get(format!("{base}/api/stats/overview"))
            .send().await.unwrap()
            .json().await.unwrap();
        assert_eq!(ov["total_requests"], 3);
        assert_eq!(ov["error_count"], 1);
        assert!((ov["cache_hit_rate"].as_f64().unwrap() - 1.0 / 3.0).abs() < 1e-9);
        assert!(ov.get("cost_today").is_some() && ov.get("budget_pressure").is_some());
        // p95 über erfolgreiche Zeilen (100, 5) -> 100.
        assert_eq!(ov["p95_latency_ms"], 100);

        // Requests-Feed: limit greift, neueste zuerst, abgeleitetes result.
        let rq: Value = client
            .get(format!("{base}/api/stats/requests?limit=2"))
            .bearer_auth("secret")
            .send().await.unwrap()
            .json().await.unwrap();
        let arr = rq["requests"].as_array().unwrap();
        assert_eq!(arr.len(), 2);
        // Neueste Zeile ist der Fehler -> result "rejected".
        assert_eq!(arr[0]["status"], 502);
        assert_eq!(arr[0]["result"], "rejected");
        assert_eq!(arr[0]["error"], "boom");
        // Die zweite ist der Cache-Treffer.
        assert_eq!(arr[1]["result"], "cached");
        assert_eq!(arr[1]["cache_hit"], true);
    }

    #[test]
    fn detects_tool_call_in_response() {
        // finish_reason = tool_calls.
        assert!(response_has_tool_call(&json!({ "choices": [{ "finish_reason": "tool_calls", "message": {} }] })));
        // tool_calls-Array im message-Objekt.
        assert!(response_has_tool_call(&json!({ "choices": [{ "finish_reason": "stop", "message": { "tool_calls": [{ "id": "x" }] } }] })));
        // Reine Textantwort -> kein Tool-Call.
        assert!(!response_has_tool_call(&json!({ "choices": [{ "finish_reason": "stop", "message": { "content": "hi" } }] })));
    }

    #[test]
    fn parses_usage_from_sse_stream() {
        let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n\
                   data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n\
                   data: {\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":7}}\n\n\
                   data: [DONE]\n\n";
        let (p, c, f) = parse_stream_usage(sse.as_bytes());
        assert_eq!(p, Some(12));
        assert_eq!(c, Some(7));
        assert_eq!(f.as_deref(), Some("stop"));
    }

    #[test]
    fn parse_usage_tolerates_missing_usage() {
        let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\ndata: [DONE]\n\n";
        let (p, c, _) = parse_stream_usage(sse.as_bytes());
        assert_eq!(p, None);
        assert_eq!(c, None);
    }

    #[test]
    fn status_classification() {
        assert!(matches!(classify_status(StatusCode::INTERNAL_SERVER_ERROR), Outcome::Transient));
        assert!(matches!(classify_status(StatusCode::REQUEST_TIMEOUT), Outcome::Transient));
        assert!(matches!(classify_status(StatusCode::TOO_MANY_REQUESTS), Outcome::KeyExhausted));
        assert!(matches!(classify_status(StatusCode::UNAUTHORIZED), Outcome::KeyExhausted));
        assert!(matches!(classify_status(StatusCode::PAYMENT_REQUIRED), Outcome::KeyExhausted));
        assert!(matches!(classify_status(StatusCode::BAD_REQUEST), Outcome::BadRequest));
    }

    /// Ein toter Key (401) führt zur Rotation auf den nächsten Key statt zum
    /// Request-Fehler (T3.2). Der Mock antwortet beim ersten Aufruf mit 401, danach 200.
    #[tokio::test]
    async fn dead_key_rotates_instead_of_failing() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let calls = Arc::new(AtomicUsize::new(0));
        let mock = {
            let calls = calls.clone();
            Router::new().route(
                "/chat/completions",
                post(move || {
                    let calls = calls.clone();
                    async move {
                        let n = calls.fetch_add(1, Ordering::SeqCst);
                        if n == 0 {
                            (StatusCode::UNAUTHORIZED, Json(json!({ "error": "dead key" }))).into_response()
                        } else {
                            Json(json!({
                                "id": "x", "object": "chat.completion",
                                "choices": [{ "index": 0, "message": { "role": "assistant", "content": "ok" }, "finish_reason": "stop" }],
                                "usage": { "prompt_tokens": 1, "completion_tokens": 1 }
                            }))
                            .into_response()
                        }
                    }
                }),
            )
        };
        let mock_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_addr = mock_listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(mock_listener, mock).await.unwrap() });

        std::env::set_var("LLMUX_TEST_KEY_A", "dead");
        std::env::set_var("LLMUX_TEST_KEY_B", "good");
        let yaml = format!(
            r#"
server: {{ host: "127.0.0.1", port: 0 }}
retry: {{ max_retries: 0, backoff_initial_ms: 1, backoff_max_ms: 1 }}
providers:
  p:
    enabled: true
    base_url: "http://{mock_addr}"
    keys:
      - {{ env: "LLMUX_TEST_KEY_A", weight: 1.0 }}
      - {{ env: "LLMUX_TEST_KEY_B", weight: 1.0 }}
models:
  - {{ provider: p, model: "m1", tier: 1, context: 8000, supports_tools: true, input_per_mtok: 0.0, output_per_mtok: 0.0 }}
classification:
  simple_text:       {{ min_tier: 1 }}
  summarize:         {{ min_tier: 1 }}
  code_review:       {{ min_tier: 1 }}
  architecture:      {{ min_tier: 1 }}
  private_sensitive: {{ min_tier: 1 }}
"#
        );
        let cfg: Config = serde_yaml::from_str(&yaml).unwrap();
        let state = Arc::new(AppState {
            cfg,
            http: reqwest::Client::new(),
            store: Store::open(":memory:").unwrap(),
            sessions: SessionStore::default(),
            skill_sessions: crate::skills::SkillSessionStore::default(),
            breakers: router::CircuitBreaker::default(),
        });
        let app = build_router(state.clone());
        let llmux_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let llmux_addr = llmux_listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(llmux_listener, app).await.unwrap() });

        let client = reqwest::Client::new();
        let url = format!("http://{llmux_addr}/v1/chat/completions");
        let body = json!({ "messages": [{ "role": "user", "content": "hi" }] });
        let resp = client.post(&url).json(&body).send().await.unwrap();

        assert_eq!(resp.status(), 200, "Rotation muss den toten Key überbrücken");
        assert_eq!(calls.load(Ordering::SeqCst), 2, "erst 401, dann rotierter 200");

        std::env::remove_var("LLMUX_TEST_KEY_A");
        std::env::remove_var("LLMUX_TEST_KEY_B");
    }

    /// Nicht unterstützte Request-Felder werden vor dem Weiterleiten entfernt; der
    /// Request gelangt trotzdem erfolgreich zum Provider (T3.4).
    #[tokio::test]
    async fn unsupported_params_are_stripped() {
        use std::sync::Mutex;

        let seen: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
        let mock = {
            let seen = seen.clone();
            Router::new().route(
                "/chat/completions",
                post(move |Json(body): Json<Value>| {
                    let seen = seen.clone();
                    async move {
                        *seen.lock().unwrap() = Some(body);
                        Json(json!({
                            "id": "x", "object": "chat.completion",
                            "choices": [{ "index": 0, "message": { "role": "assistant", "content": "ok" }, "finish_reason": "stop" }],
                            "usage": { "prompt_tokens": 1, "completion_tokens": 1 }
                        }))
                    }
                }),
            )
        };
        let mock_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_addr = mock_listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(mock_listener, mock).await.unwrap() });

        // Provider strippt logit_bias, das Modell zusätzlich frequency_penalty.
        let yaml = format!(
            r#"
server: {{ host: "127.0.0.1", port: 0 }}
providers:
  p: {{ enabled: true, base_url: "http://{mock_addr}", strip_params: ["logit_bias"] }}
models:
  - {{ provider: p, model: "m1", tier: 1, context: 8000, supports_tools: true, input_per_mtok: 0.0, output_per_mtok: 0.0, strip_params: ["frequency_penalty"] }}
classification:
  simple_text:       {{ min_tier: 1 }}
  summarize:         {{ min_tier: 1 }}
  code_review:       {{ min_tier: 1 }}
  architecture:      {{ min_tier: 1 }}
  private_sensitive: {{ min_tier: 1 }}
"#
        );
        let cfg: Config = serde_yaml::from_str(&yaml).unwrap();
        let state = Arc::new(AppState {
            cfg,
            http: reqwest::Client::new(),
            store: Store::open(":memory:").unwrap(),
            sessions: SessionStore::default(),
            skill_sessions: crate::skills::SkillSessionStore::default(),
            breakers: router::CircuitBreaker::default(),
        });
        let app = build_router(state.clone());
        let llmux_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let llmux_addr = llmux_listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(llmux_listener, app).await.unwrap() });

        let client = reqwest::Client::new();
        let url = format!("http://{llmux_addr}/v1/chat/completions");
        let body = json!({
            "messages": [{ "role": "user", "content": "hi" }],
            "frequency_penalty": 0.5,
            "logit_bias": { "50256": -100 },
            "temperature": 0.2
        });
        let resp = client.post(&url).json(&body).send().await.unwrap();
        assert_eq!(resp.status(), 200);

        let received = seen.lock().unwrap().clone().expect("mock erhielt einen Request");
        assert!(received.get("frequency_penalty").is_none(), "frequency_penalty muss entfernt sein");
        assert!(received.get("logit_bias").is_none(), "logit_bias muss entfernt sein");
        // Unbetroffene Felder bleiben erhalten.
        assert_eq!(received["temperature"], 0.2);
    }

    /// Ein Alias im `model`-Feld erzwingt das konfigurierte Zielmodell statt der
    /// (günstigeren) dynamischen Auswahl (T3.3).
    #[tokio::test]
    async fn model_alias_routes_to_configured_target() {
        use std::sync::Mutex;

        let seen: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
        let mock = {
            let seen = seen.clone();
            Router::new().route(
                "/chat/completions",
                post(move |Json(body): Json<Value>| {
                    let seen = seen.clone();
                    async move {
                        *seen.lock().unwrap() = Some(body);
                        Json(json!({
                            "id": "x", "object": "chat.completion",
                            "choices": [{ "index": 0, "message": { "role": "assistant", "content": "ok" }, "finish_reason": "stop" }],
                            "usage": { "prompt_tokens": 1, "completion_tokens": 1 }
                        }))
                    }
                }),
            )
        };
        let mock_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_addr = mock_listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(mock_listener, mock).await.unwrap() });

        // basic ist günstiger und würde dynamisch gewählt; Alias zwingt zu premium.
        let yaml = format!(
            r#"
server: {{ host: "127.0.0.1", port: 0 }}
providers:
  p: {{ enabled: true, base_url: "http://{mock_addr}" }}
models:
  - {{ provider: p, model: "basic",   tier: 1, context: 8000, supports_tools: true, input_per_mtok: 0.1, output_per_mtok: 0.1 }}
  - {{ provider: p, model: "premium", tier: 1, context: 8000, supports_tools: true, input_per_mtok: 9.0, output_per_mtok: 9.0 }}
aliases:
  best: "premium"
classification:
  simple_text:       {{ min_tier: 1 }}
  summarize:         {{ min_tier: 1 }}
  code_review:       {{ min_tier: 1 }}
  architecture:      {{ min_tier: 1 }}
  private_sensitive: {{ min_tier: 1 }}
"#
        );
        let cfg: Config = serde_yaml::from_str(&yaml).unwrap();
        let state = Arc::new(AppState {
            cfg,
            http: reqwest::Client::new(),
            store: Store::open(":memory:").unwrap(),
            sessions: SessionStore::default(),
            skill_sessions: crate::skills::SkillSessionStore::default(),
            breakers: router::CircuitBreaker::default(),
        });
        let app = build_router(state.clone());
        let llmux_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let llmux_addr = llmux_listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(llmux_listener, app).await.unwrap() });

        let client = reqwest::Client::new();
        let url = format!("http://{llmux_addr}/v1/chat/completions");
        let body = json!({ "model": "best", "messages": [{ "role": "user", "content": "hi" }] });
        let resp = client.post(&url).json(&body).send().await.unwrap();
        assert_eq!(resp.status(), 200);

        let received = seen.lock().unwrap().clone().expect("mock erhielt einen Request");
        assert_eq!(received["model"], "premium", "Alias 'best' muss zu 'premium' routen");
    }

    /// End-to-End über einen Mock-Anthropic-Provider: der OpenAI-Request wird nach
    /// `/messages` übersetzt (system extrahiert, max_tokens gesetzt) und die Antwort
    /// zurück ins OpenAI-Format inkl. usage (T3.1).
    #[tokio::test]
    async fn anthropic_provider_translates_request_and_response() {
        use std::sync::Mutex;

        // Mock Anthropic: speichert den empfangenen Body, antwortet im Anthropic-Format.
        let seen: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
        let mock = {
            let seen = seen.clone();
            Router::new().route(
                "/messages",
                post(move |Json(body): Json<Value>| {
                    let seen = seen.clone();
                    async move {
                        *seen.lock().unwrap() = Some(body);
                        Json(json!({
                            "id": "msg_abc",
                            "type": "message",
                            "role": "assistant",
                            "model": "claude-mock",
                            "stop_reason": "end_turn",
                            "content": [{ "type": "text", "text": "Hallo!" }],
                            "usage": { "input_tokens": 9, "output_tokens": 4 }
                        }))
                    }
                }),
            )
        };
        let mock_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_addr = mock_listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(mock_listener, mock).await.unwrap() });

        std::env::set_var("LLMUX_TEST_ANTHROPIC_KEY", "sk-test");
        let yaml = format!(
            r#"
server: {{ host: "127.0.0.1", port: 0 }}
providers:
  anthropic: {{ enabled: true, kind: anthropic, base_url: "http://{mock_addr}", api_key_env: "LLMUX_TEST_ANTHROPIC_KEY" }}
models:
  - {{ provider: anthropic, model: "claude-mock", tier: 1, context: 200000, supports_tools: true, input_per_mtok: 3.0, output_per_mtok: 15.0 }}
classification:
  simple_text:       {{ min_tier: 1 }}
  summarize:         {{ min_tier: 1 }}
  code_review:       {{ min_tier: 1 }}
  architecture:      {{ min_tier: 1 }}
  private_sensitive: {{ min_tier: 1 }}
"#
        );
        let cfg: Config = serde_yaml::from_str(&yaml).unwrap();
        let state = Arc::new(AppState {
            cfg,
            http: reqwest::Client::new(),
            store: Store::open(":memory:").unwrap(),
            sessions: SessionStore::default(),
            skill_sessions: crate::skills::SkillSessionStore::default(),
            breakers: router::CircuitBreaker::default(),
        });
        let app = build_router(state.clone());
        let llmux_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let llmux_addr = llmux_listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(llmux_listener, app).await.unwrap() });

        let client = reqwest::Client::new();
        let url = format!("http://{llmux_addr}/v1/chat/completions");
        let body = json!({
            "messages": [
                { "role": "system", "content": "Du bist hilfreich." },
                { "role": "user", "content": "Hallo" }
            ]
        });
        let resp = client.post(&url).json(&body).send().await.unwrap();
        assert_eq!(resp.status(), 200);
        let out: Value = resp.json().await.unwrap();

        // Antwort ist OpenAI-geformt inkl. usage.
        assert_eq!(out["object"], "chat.completion");
        assert_eq!(out["choices"][0]["message"]["content"], "Hallo!");
        assert_eq!(out["choices"][0]["finish_reason"], "stop");
        assert_eq!(out["usage"]["prompt_tokens"], 9);
        assert_eq!(out["usage"]["completion_tokens"], 4);

        // Request wurde nach Anthropic übersetzt: system extrahiert, max_tokens gesetzt.
        let received = seen.lock().unwrap().clone().expect("mock erhielt einen Request");
        assert_eq!(received["system"], "Du bist hilfreich.");
        assert!(received["max_tokens"].as_u64().unwrap() > 0);
        assert_eq!(received["messages"][0]["role"], "user");

        std::env::remove_var("LLMUX_TEST_ANTHROPIC_KEY");
    }

    /// End-to-End über einen Mock-Provider: Streaming reicht SSE durch, loggt reale
    /// Usage (T2.1) und cached die Antwort; die zweite identische Anfrage kommt aus
    /// dem Cache, ohne den Provider erneut zu treffen (T2.2).
    #[tokio::test]
    async fn streaming_logs_real_usage_and_serves_from_cache() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let hits = Arc::new(AtomicUsize::new(0));
        const SSE: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n\
            data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n\
            data: {\"choices\":[],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":5}}\n\n\
            data: [DONE]\n\n";

        // Mock-Provider: zählt Aufrufe, antwortet mit fester SSE.
        let mock = {
            let hits = hits.clone();
            Router::new().route(
                "/chat/completions",
                post(move || {
                    let hits = hits.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        ([("content-type", "text/event-stream")], SSE)
                    }
                }),
            )
        };
        let mock_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_addr = mock_listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(mock_listener, mock).await.unwrap() });

        // llmux mit Cache an, ein lokales tier-1-Modell, das auf den Mock zeigt.
        let yaml = format!(
            r#"
server: {{ host: "127.0.0.1", port: 0 }}
cache: {{ enabled: true, ttl_seconds: 600, max_conversation_messages: 5, eviction_interval_seconds: 300 }}
providers:
  mock: {{ enabled: true, base_url: "http://{mock_addr}", local: true }}
models:
  - {{ provider: mock, model: "m1", tier: 1, context: 8000, supports_tools: true, input_per_mtok: 1.0, output_per_mtok: 1.0 }}
classification:
  simple_text:       {{ min_tier: 1 }}
  summarize:         {{ min_tier: 1 }}
  code_review:       {{ min_tier: 1 }}
  architecture:      {{ min_tier: 1 }}
  private_sensitive: {{ min_tier: 1, local_only: true }}
"#
        );
        let cfg: Config = serde_yaml::from_str(&yaml).unwrap();
        let state = Arc::new(AppState {
            cfg,
            http: reqwest::Client::new(),
            store: Store::open(":memory:").unwrap(),
            sessions: SessionStore::default(),
            skill_sessions: crate::skills::SkillSessionStore::default(),
            breakers: router::CircuitBreaker::default(),
        });
        let app = build_router(state.clone());
        let llmux_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let llmux_addr = llmux_listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(llmux_listener, app).await.unwrap() });

        let client = reqwest::Client::new();
        let url = format!("http://{llmux_addr}/v1/chat/completions");
        let body = json!({ "stream": true, "messages": [{ "role": "user", "content": "hello" }] });

        // 1. Anfrage: Provider-Aufruf, SSE durchgereicht, kein Cache-Header.
        let r1 = client.post(&url).json(&body).send().await.unwrap();
        assert_eq!(r1.status(), 200);
        assert!(r1.headers().get("x-llmux-cache").is_none());
        let chunk = r1.text().await.unwrap();
        assert!(chunk.contains("[DONE]"));
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // T2.1: am Stream-Ende wurde reale Usage geloggt (11/5), Status 200.
        // Kurzer Yield, damit der Insert sicher abgeschlossen ist.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let (status, pt, ct, cost, cache_hit) = state.store.last_request().unwrap();
        assert_eq!((status, pt, ct, cache_hit), (200, 11, 5, 0));
        assert!(cost > 0.0, "real_cost_usd muss > 0 sein, war {cost}");

        // 2. identische Anfrage: Cache-Treffer, Provider wird NICHT erneut aufgerufen.
        let r2 = client.post(&url).json(&body).send().await.unwrap();
        assert_eq!(r2.status(), 200);
        assert_eq!(
            r2.headers().get("x-llmux-cache").and_then(|v| v.to_str().ok()),
            Some("hit")
        );
        let replay = r2.text().await.unwrap();
        assert!(replay.contains("[DONE]"));
        assert_eq!(hits.load(Ordering::SeqCst), 1, "Cache-Treffer darf den Provider nicht erneut treffen");
    }
