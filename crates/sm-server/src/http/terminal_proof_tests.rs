mod mobile_terminal_ml_dsa {
    use super::*;
    use aws_lc_rs::{
        encoding::AsDer,
        signature::{KeyPair, PqdsaKeyPair, ML_DSA_65_SIGNING},
    };

    // Signed on a disposable Android 15 emulator by DeviceKeyManager. The app
    // restarted between ticket and socket. This fixture has only public keys,
    // synthetic request fields and signatures. There is no usable ticket.
    #[test]
    fn android_ticket_and_socket_match_the_server_transcripts() {
        let sample: Value =
            serde_json::from_str(include_str!("fixtures/android-terminal-proof.json")).unwrap();
        let field = |name: &str| sample[name].as_str().unwrap();
        let actor = "Owner@example.invalid";
        let message = mobile_terminal_ticket_message(
            "POST",
            "/client/sessions/demo/attach-ticket",
            "demo",
            actor,
            field("device"),
            field("timestamp"),
            field("nonce"),
        );
        verify_mobile_terminal_p256_signature(field("p256"), field("signature"), &message).unwrap();
        let body = Bytes::from(sample["body"].to_string());
        let ticket = terminal_proof::ticket(Some(body), field("nonce"), &message);
        assert_eq!(ticket.status(), "verified");

        let frame =
            parse_mobile_terminal_auth_message(Message::Text(sample["socket"].to_string().into()))
                .unwrap();
        assert_eq!(frame.device_key_id.as_deref(), Some(field("device")));
        let message = mobile_terminal_ws_message(
            frame.ticket_id.as_deref().unwrap(),
            "demo",
            actor,
            field("device"),
            frame.nonce.as_deref().unwrap(),
        );
        verify_mobile_terminal_p256_signature(
            field("p256"),
            frame.signature.as_deref().unwrap(),
            &message,
        )
        .unwrap();
        assert_eq!(
            ticket.socket(frame.ml_dsa_65_signature.as_deref(), &message),
            "verified"
        );
    }

    fn sign(key: &PqdsaKeyPair, text: &str) -> String {
        let mut bytes = vec![0; ML_DSA_65_SIGNING.signature_len()];
        let size = key.sign(text.as_bytes(), &mut bytes).unwrap();
        STANDARD.encode(&bytes[..size])
    }

    fn request(ec: &SigningKey, key: &PqdsaKeyPair, bound: &PqdsaKeyPair) -> Request {
        let der = key.public_key().as_der().unwrap();
        let bound = bound.public_key().as_der().unwrap();
        let nonce = format!(
            "random.{}",
            URL_SAFE_NO_PAD.encode(Sha256::digest(bound.as_ref()))
        );
        let mut request = attach_ticket_request(ec, &nonce);
        let text = mobile_terminal_ticket_message(
            "POST",
            request.uri().path(),
            "fork1001",
            "local_bypass",
            "test-device",
            request.headers()["x-sm-device-timestamp"].to_str().unwrap(),
            &nonce,
        );
        *request.body_mut() = Body::from(json!({
            "mode": "terminal",
            "ml_dsa_65": { "public_key": STANDARD.encode(der.as_ref()), "signature": sign(key, &text) }
        }).to_string());
        request
    }

    async fn issue(state: &AppState, request: Request, status: StatusCode) -> Value {
        let response = router(state.clone()).oneshot(request).await.unwrap();
        let (actual, json) = response_json(response).await;
        assert_eq!(actual, status);
        json
    }

    #[tokio::test]
    async fn verifies_both_steps_and_preserves_mandatory_signatures_and_single_use() {
        let ec = SigningKey::random(&mut OsRng);
        let key = PqdsaKeyPair::generate(&ML_DSA_65_SIGNING).unwrap();
        let state = AppState::new(mobile_ticket_config(&ec));
        let wrong = SigningKey::random(&mut OsRng);
        issue(
            &state,
            request(&wrong, &key, &key),
            StatusCode::UNAUTHORIZED,
        )
        .await;
        let ticket = issue(&state, request(&ec, &key, &key), StatusCode::OK).await;
        assert!(ticket.get("ml_dsa_65").is_none());
        let replay = issue(&state, request(&ec, &key, &key), StatusCode::UNAUTHORIZED).await;
        assert_eq!(replay["detail"], "Device signature nonce was already used");

        let id = ticket["ticket_id"].as_str().unwrap();
        let text =
            mobile_terminal_ws_message(id, "fork1001", "local_bypass", "test-device", "fresh");
        let proof = sign(&key, &text);
        let mut frame = signed_mobile_terminal_auth_frame(&wrong, &ticket, "fresh");
        frame.ml_dsa_65_signature = Some(proof.clone());
        let error = consume_mobile_terminal_ticket(&state, &frame).unwrap_err();
        assert_eq!(api_error_status_detail(error).0, StatusCode::UNAUTHORIZED);
        assert!(state
            .mobile_terminal_active_attaches
            .lock()
            .unwrap()
            .is_empty());

        let classic = signed_mobile_terminal_auth_frame(&ec, &ticket, "fresh");
        let frame = parse_mobile_terminal_auth_message(Message::Text(
            json!({
                "type": "auth", "ticket_id": id, "ticket_secret": ticket["ticket_secret"],
                "device_key_id": "test-device", "nonce": "fresh", "signature": classic.signature,
                "ml_dsa_65_signature": proof
            })
            .to_string()
            .into(),
        ))
        .unwrap();
        let (consumed, _, _) = consume_mobile_terminal_ticket(&state, &frame).unwrap();
        let observation = consumed.ml_dsa_65;
        assert_eq!(observation.status(), "verified");
        assert_eq!(
            observation.socket(frame.ml_dsa_65_signature.as_deref(), &text),
            "verified"
        );
        assert_eq!(observation.socket(Some(&proof), "different"), "invalid");
        let other = PqdsaKeyPair::generate(&ML_DSA_65_SIGNING).unwrap();
        assert_eq!(
            observation.socket(Some(&sign(&other, &text)), &text),
            "invalid"
        );
        assert_eq!(observation.socket(None, &text), "missing");
        assert!(consume_mobile_terminal_ticket(&state, &frame).is_err());
    }

    #[test]
    fn malformed_optional_socket_fields_cannot_invalidate_v1_auth() {
        for raw in [
            r#"{"type":"auth","ml_dsa_65_signature":{"unexpected":true}}"#,
            r#"{"type":"auth","ml_dsa_65_signature":"a","ml_dsa_65_signature":"b"}"#,
        ] {
            let frame = parse_mobile_terminal_auth_message(Message::Text(raw.into())).unwrap();
            assert_eq!(frame.ml_dsa_65_signature.as_deref(), Some(""));
        }
        assert_eq!(terminal_proof::socket_signature(r#"{"type":"auth"}"#), None);
    }

    #[tokio::test]
    async fn substituted_keys_and_malformed_or_missing_extensions_do_not_control_access() {
        let ec = SigningKey::random(&mut OsRng);
        let key = PqdsaKeyPair::generate(&ML_DSA_65_SIGNING).unwrap();
        let other = PqdsaKeyPair::generate(&ML_DSA_65_SIGNING).unwrap();
        let mut forged = request(&ec, &key, &key);
        *forged.body_mut() = Body::from(
            json!({"ml_dsa_65": {
                "public_key": STANDARD.encode(key.public_key().as_der().unwrap().as_ref()),
                "signature": sign(&key, "unrelated")
            }})
            .to_string(),
        );
        let mut oversized = request(&ec, &key, &key);
        *oversized.body_mut() = Body::from("x".repeat(16 * 1024));
        let mut malformed = request(&ec, &key, &key);
        *malformed.body_mut() = Body::from(r#"{"ml_dsa_65":false}"#);
        for (req, expected) in [
            (request(&ec, &key, &other), "invalid"),
            (forged, "invalid"),
            (oversized, "invalid"),
            (malformed, "invalid"),
            (attach_ticket_request(&ec, "legacy"), "missing"),
            (request(&ec, &key, &key), "verified"),
        ] {
            let state = AppState::new(mobile_ticket_config(&ec));
            let ticket = issue(&state, req, StatusCode::OK).await;
            let mut frame = signed_mobile_terminal_auth_frame(&ec, &ticket, "fresh");
            frame.ml_dsa_65_signature = Some("invalid".to_owned());
            let (consumed, _, _) = consume_mobile_terminal_ticket(&state, &frame).unwrap();
            let observed = consumed.ml_dsa_65;
            assert_eq!(observed.status(), expected);
            assert_eq!(
                observed.socket(frame.ml_dsa_65_signature.as_deref(), "fresh"),
                "invalid"
            );
            assert_eq!(observed.socket(Some(&"x".repeat(8000)), "fresh"), "invalid");
        }
    }
}
