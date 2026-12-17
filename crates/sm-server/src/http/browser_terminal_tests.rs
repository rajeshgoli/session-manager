fn browser_terminal_state() -> AppState {
    let mut config = google_auth_config();
    config.cloudflare_access = cloudflare_access_config().cloudflare_access;
    config.paths.state_file = write_session_state("fork1001", "running");
    config.mobile_terminal.enabled = true;
    let state = AppState::new(config);
    seed_cloudflare_access_jwks(&state);
    state
}

fn browser_terminal_request(
    method: Method,
    path: &str,
    assertion: Option<&str>,
    origin: &str,
) -> Request {
    owner_web_request(
        method,
        path,
        "sm.example.com",
        assertion,
        &[("origin", origin)],
        &json!({}),
    )
}

async fn mint_browser_terminal_ticket(state: &AppState) -> Value {
    let assertion =
        test_browser_access_assertion("sm-browser-aud", "rajeshgoli@gmail.com", 4_102_444_800);
    let response = router(state.clone())
        .oneshot(browser_terminal_request(
            Method::POST,
            "/client/sessions/fork1001/browser-attach-ticket",
            Some(&assertion),
            "https://sm.example.com",
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response_json(response).await.1
}

fn browser_terminal_frame(ticket: &Value) -> MobileTerminalAuthFrame {
    serde_json::from_value(json!({"type":"auth", "ticket_id":ticket["ticket_id"], "ticket_secret":ticket["ticket_secret"], "output_ack":true})).unwrap()
}

#[tokio::test]
async fn browser_terminal_requires_owner_login_and_same_origin_for_mint_and_upgrade() {
    let state = browser_terminal_state();
    let owner =
        test_browser_access_assertion("sm-browser-aud", "rajeshgoli@gmail.com", 4_102_444_800);
    let outsider =
        test_browser_access_assertion("sm-browser-aud", "outsider@example.com", 4_102_444_800);
    for (method, path) in [
        (Method::POST, "/client/sessions/fork1001/terminal-images"),
        (
            Method::POST,
            "/client/sessions/fork1001/browser-attach-ticket",
        ),
        (Method::GET, "/client/terminal"),
    ] {
        for (assertion, origin, agent) in [
            (None, "https://sm.example.com", false),
            (Some(outsider.as_str()), "https://sm.example.com", false),
            (Some(owner.as_str()), "https://evil.example.com", false),
            (Some(owner.as_str()), "", false),
            (Some(owner.as_str()), "https://sm.example.com", true),
        ] {
            let mut request = browser_terminal_request(method.clone(), path, assertion, origin);
            if agent {
                request
                    .headers_mut()
                    .insert("x-sm-session-id", "agent".parse().unwrap());
            }
            let response = router(state.clone()).oneshot(request).await.unwrap();
            assert!(
                matches!(
                    response.status(),
                    StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
                ),
                "{path}: {}",
                response.status()
            );
        }
    }
}

#[tokio::test]
async fn browser_terminal_image_upload_stores_bytes_and_rejects_invalid_requests() {
    let state = browser_terminal_state();
    let owner = test_browser_access_assertion("sm-browser-aud", "rajeshgoli@gmail.com", 4_102_444_800);
    let image = STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aZuoAAAAASUVORK5CYII=").unwrap();
    for (id, mime, data, expected) in [
        ("missing", "image/png", STANDARD.encode(&image), StatusCode::NOT_FOUND),
        ("fork1001", "image/png", "not base64!".into(), StatusCode::BAD_REQUEST),
        ("fork1001", "image/png", STANDARD.encode(b"not an image"), StatusCode::BAD_REQUEST),
        ("fork1001", "image/svg+xml", STANDARD.encode(b"<svg/>"), StatusCode::BAD_REQUEST),
        ("fork1001", "image/png", STANDARD.encode(&image), StatusCode::OK),
    ] {
        let request = owner_web_request(Method::POST, &format!("/client/sessions/{id}/terminal-images"),
            "sm.example.com", Some(&owner), &[("origin", "https://sm.example.com")], &json!({"mime":mime,"data":data}));
        let response = router(state.clone()).oneshot(request).await.unwrap();
        assert_eq!(response.status(), expected);
        if expected == StatusCode::OK {
            let body = response_json(response).await.1;
            let path = StdPath::new(body["path"].as_str().unwrap());
            assert!(path.is_absolute());
            assert_eq!(fs::read(path).unwrap(), image);
            fs::remove_file(path).unwrap();
        }
    }
}

#[tokio::test]
async fn browser_terminal_ticket_is_short_lived_single_use_and_bound_to_login() {
    let state = browser_terminal_state();
    let ticket = mint_browser_terminal_ticket(&state).await;
    assert_eq!(ticket["ws_url"], "/client/terminal");
    assert_eq!(ticket["server_instance"], state.server_instance);
    assert_eq!(ticket["direct"][0]["url"], "ws://localhost:8420/client/terminal");
    assert_eq!(ticket["direct"].as_array().unwrap().len(), 1);
    let id = ticket["ticket_id"].as_str().unwrap();
    {
        let tickets = state.mobile_terminal_tickets.lock().unwrap();
        assert_eq!(tickets[id].kind, TerminalTicketKind::Browser);
        assert_eq!(
            tickets[id].expires_at_unix - tickets[id].created_at_unix,
            30
        );
        assert!(!format!("{:?}", tickets[id]).contains(ticket["ticket_secret"].as_str().unwrap()));
    }
    let mut frame = browser_terminal_frame(&ticket);
    // Even knowing the internal device marker cannot bypass upgrade authentication.
    frame.device_key_id = Some("browser".into());
    assert!(consume_terminal_ticket(&state, &frame, None, false).is_err());
    assert!(consume_terminal_ticket(&state, &frame, Some("outsider@example.com"), false).is_err());
    let (_, attach, _) =
        consume_terminal_ticket(&state, &frame, Some("rajeshgoli@gmail.com"), false).unwrap();
    remove_mobile_terminal_active_attach(&state, &attach);
    assert!(consume_terminal_ticket(&state, &frame, Some("rajeshgoli@gmail.com"), false).is_err());
    let ticket = mint_browser_terminal_ticket(&state).await;
    state
        .mobile_terminal_tickets
        .lock()
        .unwrap()
        .get_mut(ticket["ticket_id"].as_str().unwrap())
        .unwrap()
        .expires_at_unix = 0;
    assert!(consume_terminal_ticket(
        &state,
        &browser_terminal_frame(&ticket),
        Some("rajeshgoli@gmail.com"),
        false
    )
    .is_err());
}

#[tokio::test]
async fn browser_terminal_ticket_advertises_lan_only_when_enabled() {
    let mut state = browser_terminal_state();
    state.config.terminal_direct.lan.enabled = true;
    state.config.terminal_direct.lan.hostname = "studio-lan.example.com".to_owned();
    state.config.terminal_direct.lan.port = 9443;
    let ticket = mint_browser_terminal_ticket(&state).await;
    assert_eq!(ticket["direct"].as_array().unwrap().len(), 2);
    assert_eq!(
        ticket["direct"][1],
        json!({
            "url": "wss://studio-lan.example.com:9443/client/terminal",
            "probe": "https://studio-lan.example.com:9443/client/terminal/probe",
        })
    );
}

#[tokio::test]
async fn browser_terminal_does_not_remove_phone_signature_requirement() {
    let key = SigningKey::random(&mut OsRng);
    let state = AppState::new(mobile_ticket_config(&key));
    let ticket = mint_mobile_attach_ticket(&state, &key, "phone-proof").await;
    let mut frame = signed_mobile_terminal_auth_frame(&key, &ticket, "ws-proof");
    frame.signature = None;
    assert!(consume_terminal_ticket(&state, &frame, None, false).is_err());
    assert!(consume_terminal_ticket(&state, &frame, Some("rajeshgoli@gmail.com"), false).is_err());
    assert!(browser_terminal::direct_ticket_email(&state, &frame).is_err());
}

#[tokio::test]
async fn browser_terminal_probe_and_direct_upgrade_require_the_expected_peer_and_origin() {
    let state = browser_terminal_state();
    let app = router(state.clone());
    let get = Request::builder()
        .uri("/client/terminal/probe")
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(get).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["access-control-allow-origin"], "https://sm.example.com");
    assert_eq!(response.headers()["vary"], "Origin");
    assert_eq!(response_json(response).await.1["instance"], state.server_instance);
    let options = Request::builder()
        .method(Method::OPTIONS)
        .uri("/client/terminal/probe")
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(options).await.unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert_eq!(response.headers()["access-control-allow-private-network"], "true");
    assert_eq!(response.headers()["access-control-allow-methods"], "GET");
    for (host, origin, peer, accepted) in [
        ("localhost:8420", "https://sm.example.com", "127.0.0.1:1234", true),
        ("localhost:8420", "https://evil.example.com", "127.0.0.1:1234", false),
        ("localhost:8421", "https://sm.example.com", "127.0.0.1:1234", false),
        ("localhost:8420", "https://sm.example.com", "192.0.2.1:1234", false),
    ] {
        let mut request = Request::builder()
            .uri("/client/terminal")
            .header("host", host)
            .header("origin", origin)
            .body(Body::empty())
            .unwrap();
        request.extensions_mut().insert(ConnectInfo(peer.parse::<SocketAddr>().unwrap()));
        assert_eq!(browser_terminal::direct_route(&state, &request).is_some(), accepted);
    }
    let mut remote = Request::builder()
        .uri("/client/terminal")
        .header("host", "localhost:8420")
        .header("origin", "https://sm.example.com")
        .body(Body::empty())
        .unwrap();
    remote
        .extensions_mut()
        .insert(ConnectInfo("192.0.2.1:1234".parse::<SocketAddr>().unwrap()));
    assert_eq!(app.oneshot(remote).await.unwrap().status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn browser_terminal_authenticated_websocket_echoes_input_and_detaches() {
    use tokio_tungstenite::{
        connect_async,
        tungstenite::{client::IntoClientRequest, Message as ClientMessage},
    };
    struct TestTmux(String);
    impl Drop for TestTmux {
        fn drop(&mut self) {
            let _ = Command::new("tmux")
                .args(["-L", &self.0, "kill-server"])
                .output();
        }
    }
    let tmux = TestTmux(format!(
        "sm-browser-test-{}",
        OffsetDateTime::now_utc().unix_timestamp_nanos()
    ));
    let created = Command::new("tmux")
        .args([
            "-L",
            &tmux.0,
            "-f",
            "/dev/null",
            "new-session",
            "-d",
            "-s",
            "terminal",
            "cat",
        ])
        .output()
        .unwrap();
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = browser_terminal_state().with_listen_port(addr.port());
    let ticket = mint_browser_terminal_ticket(&state).await;
    {
        let mut tickets = state.mobile_terminal_tickets.lock().unwrap();
        let stored = tickets
            .get_mut(ticket["ticket_id"].as_str().unwrap())
            .unwrap();
        stored.tmux_socket_name = Some(tmux.0.clone());
        stored.tmux_session = "terminal".into();
    }
    let app = router(state.clone());
    let server = tokio::spawn(async move {
        axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
            .await
            .unwrap();
    });
    let assertion =
        test_browser_access_assertion("sm-browser-aud", "rajeshgoli@gmail.com", 4_102_444_800);
    let request = || {
        let mut req = format!("ws://{addr}/client/terminal")
            .into_client_request()
            .unwrap();
        req.headers_mut()
            .insert("host", "sm.example.com".parse().unwrap());
        req.headers_mut()
            .insert("origin", "https://sm.example.com".parse().unwrap());
        req.headers_mut()
            .insert("cf-access-jwt-assertion", assertion.parse().unwrap());
        req
    };
    let mut missing = request();
    missing.headers_mut().remove("cf-access-jwt-assertion");
    assert!(connect_async(missing).await.is_err());
    let mut foreign = request();
    foreign
        .headers_mut()
        .insert("origin", "https://evil.example.com".parse().unwrap());
    assert!(connect_async(foreign).await.is_err());
    let mut direct = format!("ws://{addr}/client/terminal")
        .into_client_request()
        .unwrap();
    direct
        .headers_mut()
        .insert("host", format!("localhost:{}", addr.port()).parse().unwrap());
    direct
        .headers_mut()
        .insert("origin", "https://sm.example.com".parse().unwrap());
    let mut wrong_origin = direct.clone();
    wrong_origin
        .headers_mut()
        .insert("origin", "https://evil.example.com".parse().unwrap());
    assert!(connect_async(wrong_origin).await.is_err());
    let (mut client, _) = connect_async(direct).await.unwrap();
    client.send(ClientMessage::Text(json!({"type":"auth", "ticket_id":ticket["ticket_id"], "ticket_secret":ticket["ticket_secret"], "output_ack":true}).to_string().into())).await.unwrap();
    client
        .send(ClientMessage::Text(
            json!({"type":"resize", "cols":80, "rows":24})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let mut attached = false;
    let mut saw_pong = false;
    let mut output = Vec::new();
    timeout(Duration::from_secs(10), async {
        while let Some(message) = client.next().await {
            let message = message.unwrap();
            let ClientMessage::Text(text) = message else {
                if matches!(message, ClientMessage::Close(_)) {
                    panic!("Closed before echo: {message:?}");
                }
                client.flush().await.unwrap();
                continue;
            };
            let frame: Value = serde_json::from_str(&text).unwrap();
            if frame["type"] == "status" {
                assert_eq!(frame["state"], "attached");
                attached = true;
                client
                    .send(ClientMessage::Text(json!({"type":"ping", "id":7}).to_string().into()))
                    .await
                    .unwrap();
                client
                    .send(ClientMessage::Text(
                        json!({"type":"input", "data":"browser-terminal-echo\r"})
                            .to_string()
                            .into(),
                    ))
                    .await
                    .unwrap();
            }
            if frame["type"] == "pong" {
                assert_eq!(frame["id"], 7);
                saw_pong = true;
            }
            if frame["type"] == "output" {
                output.extend(STANDARD.decode(frame["data"].as_str().unwrap()).unwrap());
                client
                    .send(ClientMessage::Text(
                        json!({"type":"output_ack", "sequence":frame["sequence"]})
                            .to_string()
                            .into(),
                    ))
                    .await
                    .unwrap();
            }
            if saw_pong && String::from_utf8_lossy(&output).contains("browser-terminal-echo") {
                break;
            }
        }
    })
    .await
    .unwrap();
    assert!(attached);
    assert!(saw_pong);
    // The actual tmux client must see later dimensions, not just the initial size.
    for (cols, rows) in [(40, 12), (120, 36)] {
        client
            .send(ClientMessage::Text(
                json!({"type":"resize", "cols":cols, "rows":rows})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        let expected = format!("{cols}x{rows}");
        let mut observed = String::new();
        for _ in 0..40 {
            let size = Command::new("tmux")
                .args([
                    "-L",
                    &tmux.0,
                    "list-clients",
                    "-F",
                    "#{client_width}x#{client_height}",
                ])
                .output()
                .unwrap();
            observed = String::from_utf8_lossy(&size.stdout).trim().to_owned();
            if observed == expected {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(
            observed, expected,
            "tmux client must receive resize signals"
        );
    }

    assert!(String::from_utf8_lossy(&output).contains("browser-terminal-echo"));
    assert!(consume_terminal_ticket(
        &state,
        &browser_terminal_frame(&ticket),
        Some("rajeshgoli@gmail.com"),
        false
    )
    .is_err());
    client
        .send(ClientMessage::Text(
            json!({"type":"detach"}).to_string().into(),
        ))
        .await
        .unwrap();
    timeout(Duration::from_secs(5), async {
        while let Some(Ok(message)) = client.next().await {
            if matches!(message, ClientMessage::Close(_)) {
                break;
            }
        }
    })
    .await
    .unwrap();
    server.abort();
}

#[tokio::test]
async fn starting_local_agent_reports_starting_and_defers_browser_attach() {
    let mut config = google_auth_config();
    config.cloudflare_access = cloudflare_access_config().cloudflare_access;
    config.mobile_terminal.enabled = true;
    let state_file = write_session_state("localstart1", "starting");
    // Give the provisional opencode session its binding so it is live, not stopped.
    let mut raw: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    raw["sessions"][0]["provider"] = json!("opencode");
    raw["sessions"][0]["opencode"] = json!({
        "port": 18500,
        "state_dir": "/tmp/localstart1",
        "version": "1.17.9",
        "model_base_url": "http://127.0.0.1:8000/v1"
    });
    fs::write(&state_file, serde_json::to_vec(&raw).unwrap()).unwrap();
    config.paths.state_file = state_file;
    let state = AppState::new(config);
    seed_cloudflare_access_jwks(&state);
    let owner =
        test_browser_access_assertion("sm-browser-aud", "rajeshgoli@gmail.com", 4_102_444_800);

    // Watch state projects the provisional launch as `starting` in the moving section.
    let watch = router(state.clone())
        .oneshot(browser_terminal_request(
            Method::GET,
            "/watch/state",
            Some(&owner),
            "https://sm.example.com",
        ))
        .await
        .unwrap();
    assert_eq!(watch.status(), StatusCode::OK);
    let watch_body = response_json(watch).await.1;
    let row = watch_body["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == "localstart1")
        .expect("localstart1 in /watch/state");
    assert_eq!(row["state"], "starting");
    assert_eq!(row["facts"]["agent"]["state"], "starting");
    assert_eq!(row["attention"]["section"], "moving");

    // Browser attach ticket returns 503 while starting rather than attaching a missing tmux session.
    let ticket = router(state.clone())
        .oneshot(browser_terminal_request(
            Method::POST,
            "/client/sessions/localstart1/browser-attach-ticket",
            Some(&owner),
            "https://sm.example.com",
        ))
        .await
        .unwrap();
    assert_eq!(ticket.status(), StatusCode::SERVICE_UNAVAILABLE);
    let ticket_body = response_json(ticket).await.1;
    assert_eq!(ticket_body["detail"], "Session is still starting");

    // Attach descriptor explicitly reports starting and not yet attachable.
    let record = state.session_store.get_session("localstart1").unwrap().unwrap();
    let attach = attach_descriptor_payload(record);
    assert_eq!(attach["attach_supported"], false);
    assert_eq!(attach["lifecycle_state"], "starting");
    assert_eq!(attach["message"], "Session is still starting");
}
