use super::*;

#[test]
fn adapter_can_relogin_in_place_after_403_token_exception() {
    let store = InMemorySecretStore::default();
    let session = signed_in_session(&store, TradingMode::Paper);
    let http = QueuedHttp::new(vec![
        // 1) TokenException triggers SignedOutElsewhere
        Ok(HttpResponse {
            status: 403,
            body: br#"{"status":"error","error_type":"TokenException","message":"expired"}"#
                .to_vec(),
        }),
        // 2) Re-login succeeds
        Ok(HttpResponse {
            status: 200,
            body: br#"{"status":"success","data":{"user_id":"AB1234","access_token":"tok_new"}}"#
                .to_vec(),
        }),
        // 3) Next read works on the SAME adapter instance!
        Ok(HttpResponse {
            status: 200,
            body: br#"{"status":"success","data":[]}"#.to_vec(),
        }),
    ]);
    let adapter = KiteConnectAdapter::new(&http, session).with_clock(fixed_now);
    assert!(matches!(
        adapter.fetch_orders(),
        Err(BrokerError::SessionExpired(_))
    ));
    assert_eq!(
        adapter.session_info(fixed_now()).state,
        SessionState::SignedOutElsewhere
    );

    let info = adapter
        .relogin_with_request_token("req_fresh", fixed_now())
        .unwrap();
    assert_eq!(info.state, SessionState::SignedIn);
    assert!(adapter.fetch_orders().unwrap().items.is_empty());
}

#[test]
fn net_oauth_parser_sntp_codec_egress_ip_and_curl_stdin_config() {
    // 1) OAuth callback parser
    assert_eq!(
        om_broker::parse_oauth_callback_target(
            "/callback?action=login&status=success&request_token=tok_abc%2B123"
        )
        .unwrap(),
        "tok_abc+123"
    );
    assert!(matches!(
        om_broker::parse_oauth_callback_target("/callback?status=error&request_token=tok"),
        Err(BrokerError::SessionExpired(_))
    ));

    // 2) SNTP RFC 4330 packet encode + decode round-trip
    let expected_utc = fixed_now();
    let pkt = encode_sntp_server_reply(expected_utc);
    let decoded = om_broker::decode_sntp_transmit_utc(&pkt).unwrap();
    assert_eq!(decoded.timestamp(), expected_utc.timestamp());

    // 3) Egress IP lookup validates IPv4 and rejects garbage
    let ip_http = QueuedHttp::new(vec![
        Ok(HttpResponse {
            status: 200,
            body: b"198.51.100.42\n".to_vec(),
        }),
        Ok(HttpResponse {
            status: 200,
            body: b"not-an-ip".to_vec(),
        }),
    ]);
    assert_eq!(
        fetch_egress_ip(&ip_http, "https://api.ipify.org").unwrap(),
        "198.51.100.42"
    );
    assert!(matches!(
        fetch_egress_ip(&ip_http, "https://api.ipify.org"),
        Err(BrokerError::Parse(_))
    ));

    // 4) CurlHttpTransport passes -q first, uses /usr/bin/curl on Unix, disables retries, enables gzip!
    let curl = CurlHttpTransport::default();
    assert_eq!(CurlHttpTransport::cli_args()[0], "-q");
    #[cfg(unix)]
    assert_eq!(curl.binary, "/usr/bin/curl");
    let cfg = curl.build_curl_stdin_config(&HttpRequest {
        method: HttpMethod::Post,
        url: "https://api.kite.trade/orders/regular".into(),
        headers: vec![("Authorization".into(), "token key:secret".into())],
        form_body: vec![
            ("tradingsymbol".into(), "NIFTY 50".into()),
            ("quantity".into(), "10".into()),
        ],
        json_body: None,
    });
    assert!(cfg.contains("retry = 0"));
    assert!(cfg.contains("compressed"));
    assert!(cfg.contains("request = POST"));
    assert!(cfg.contains("tradingsymbol=NIFTY%2050&quantity=10"));
    assert!(cfg.contains("header = \"Authorization: token key:secret\""));
}

#[test]
fn session_pinning_after_clear_keychain_error_and_late_403() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct ControllableSecretStore {
        inner: InMemorySecretStore,
        fail_read_pinned: AtomicBool,
        fail_write_session: AtomicBool,
        fail_delete_session: AtomicBool,
    }
    impl SecretStore for ControllableSecretStore {
        fn set_secret(&self, key: &str, value: &SecretString) -> Result<(), KeychainError> {
            if self.fail_write_session.load(Ordering::SeqCst) && key.ends_with(":kite_session") {
                return Err(KeychainError::Backend(
                    "simulated keychain write fail".into(),
                ));
            }
            self.inner.set_secret(key, value)
        }
        fn get_secret(&self, key: &str) -> Result<SecretString, KeychainError> {
            if self.fail_read_pinned.load(Ordering::SeqCst) && key.ends_with(":kite_pinned_user_id")
            {
                return Err(KeychainError::Backend(
                    "simulated keychain read fail".into(),
                ));
            }
            self.inner.get_secret(key)
        }
        fn delete_secret(&self, key: &str) -> Result<(), KeychainError> {
            if self.fail_delete_session.load(Ordering::SeqCst) && key.ends_with(":kite_session") {
                return Err(KeychainError::Backend(
                    "simulated keychain delete fail".into(),
                ));
            }
            self.inner.delete_secret(key)
        }
    }

    let store = ControllableSecretStore {
        inner: InMemorySecretStore::default(),
        fail_read_pinned: AtomicBool::new(false),
        fail_write_session: AtomicBool::new(false),
        fail_delete_session: AtomicBool::new(false),
    };
    let mut mgr =
        KiteSessionManager::new("test-account", TradingMode::Paper, "06:00", &store).unwrap();
    mgr.store_app_credentials(&SecretString::new("k1"), &SecretString::new("s1"))
        .unwrap();

    // 1) Initial login as AB1234 pins dedicated key `kite_pinned_user_id`.
    let t_ab = QueuedHttp::new(vec![Ok(HttpResponse {
        status: 200,
        body: br#"{"status":"success","data":{"user_id":"AB1234","access_token":"tok_v1"}}"#
            .to_vec(),
    })]);
    mgr.exchange_request_token(&t_ab, "r1", fixed_now())
        .unwrap();

    // 2) Clear_session MUST NOT erase pinned user_id! A new manager (restart) still blocks OTHER99!
    mgr.clear_session().unwrap();
    let mut restarted =
        KiteSessionManager::new("test-account", TradingMode::Paper, "06:00", &store).unwrap();
    let t_other = QueuedHttp::new(vec![Ok(HttpResponse {
        status: 200,
        body: br#"{"status":"success","data":{"user_id":"OTHER99","access_token":"tok_other"}}"#
            .to_vec(),
    })]);
    assert!(matches!(
        restarted.exchange_request_token(&t_other, "r_other", fixed_now()),
        Err(BrokerError::SessionExpired(msg)) if msg.contains("pinned 'AB1234'")
    ));

    // 3) Keychain read error on pinned user_id MUST refuse login fail-closed!
    store.fail_read_pinned.store(true, Ordering::SeqCst);
    let t_never = QueuedHttp::new(vec![]);
    assert!(matches!(
        restarted.exchange_request_token(&t_never, "r2", fixed_now()),
        Err(BrokerError::Storage(_))
    ));
    assert_eq!(t_never.call_count(), 0);
    store.fail_read_pinned.store(false, Ordering::SeqCst);

    // 4) Re-login cleanly as AB1234 with tok_v2.
    let t_v2 = QueuedHttp::new(vec![Ok(HttpResponse {
        status: 200,
        body: br#"{"status":"success","data":{"user_id":"AB1234","access_token":"tok_v2"}}"#
            .to_vec(),
    })]);
    restarted
        .exchange_request_token(&t_v2, "r_v2", fixed_now())
        .unwrap();

    // 5) Late 403 for OLD token ("tok_v1") MUST NOT kill the new tok_v2 login!
    restarted
        .mark_signed_out_elsewhere_for_token("tok_v1")
        .unwrap();
    assert_eq!(
        restarted.session_info(fixed_now()).state,
        SessionState::SignedIn
    );

    // 6) 403 for ACTIVE token ("tok_v2") when Keychain write FAILS still marks SignedOutElsewhere in memory!
    store.fail_write_session.store(true, Ordering::SeqCst);
    assert!(restarted
        .mark_signed_out_elsewhere_for_token("tok_v2")
        .is_err());
    assert_eq!(
        restarted.session_info(fixed_now()).state,
        SessionState::SignedOutElsewhere
    );
    assert!(matches!(
        restarted.load_active_auth(fixed_now()),
        Err(BrokerError::SessionExpired(_))
    ));

    // Self-review guard: a failed clear_session() MUST NOT clear signed_out_in_memory and unmask
    // the stale Keychain bundle as SignedIn!
    store.fail_delete_session.store(true, Ordering::SeqCst);
    assert!(restarted.clear_session().is_err());
    assert_eq!(
        restarted.session_info(fixed_now()).state,
        SessionState::SignedOutElsewhere
    );
    store.fail_delete_session.store(false, Ordering::SeqCst);
}

#[test]
#[ignore = "requires loopback TCP/UDP sockets outside sandbox"]
fn real_loopback_oauth_callback_and_sntp_udp_round_trip() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    // 1) Real loopback OAuthCallbackListener survives speculative empty connect, stray path,
    //    and missing status=success before capturing the real redirect!
    let listener = OAuthCallbackListener::bind(0).unwrap();
    let addr = listener.local_addr();
    let client_thread = std::thread::spawn(move || {
        // Speculative preconnect: open & immediately close (0 bytes)
        let s0 = TcpStream::connect(addr).unwrap();
        drop(s0);

        // Stray non-/callback path
        let mut s1 = TcpStream::connect(addr).unwrap();
        s1.write_all(b"GET /favicon.ico HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .unwrap();
        let mut sink = [0u8; 256];
        let _ = s1.read(&mut sink);
        drop(s1);

        // Stray /callback missing status=success
        let mut s2 = TcpStream::connect(addr).unwrap();
        s2.write_all(b"GET /callback?request_token=incomplete HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .unwrap();
        let _ = s2.read(&mut sink);
        drop(s2);

        // Non-GET method gets 405 and keeps waiting
        let mut s2b = TcpStream::connect(addr).unwrap();
        s2b.write_all(
            b"POST /callback?request_token=bad&status=success HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
        )
        .unwrap();
        let _ = s2b.read(&mut sink);
        drop(s2b);

        // Callback with wrong OAuth state gets 400 and keeps waiting
        let mut s2c = TcpStream::connect(addr).unwrap();
        s2c.write_all(
            b"GET /callback?request_token=evil&status=success&state=wrong_nonce HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
        )
        .unwrap();
        let _ = s2c.read(&mut sink);
        drop(s2c);

        // Real Zerodha OAuth redirect split across two TCP writes with matching state
        let mut s3 = TcpStream::connect(addr).unwrap();
        s3.write_all(b"GET /call").unwrap();
        s3.flush().unwrap();
        std::thread::sleep(StdDuration::from_millis(15));
        s3.write_all(
            b"back?request_token=tok_from_browser_99&status=success&state=expected_nonce_42 HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
        )
        .unwrap();
        let mut resp = String::new();
        let _ = s3.read_to_string(&mut resp);
        assert!(resp.contains("200 OK"));
    });
    let tok = listener
        .wait_for_request_token_with_state(StdDuration::from_secs(3), Some("expected_nonce_42"))
        .unwrap();
    client_thread.join().unwrap();
    assert_eq!(tok, "tok_from_browser_99");

    // 2) Real loopback UDP SNTP client & RFC 4330 measurement
    let server_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    let server_addr = server_sock.local_addr().unwrap();
    let ntp_server = std::thread::spawn(move || {
        let mut req = [0u8; 48];
        let (_, peer) = server_sock.recv_from(&mut req).unwrap();
        assert_eq!(req[0], 0x23);
        let now = Utc::now();
        let reply = encode_sntp_server_reply_for_request(&req, now, now);
        server_sock.send_to(&reply, peer).unwrap();
    });
    let sntp = SntpClockClient::new(server_addr.to_string(), StdDuration::from_secs(2));
    let meas = sntp.query_measurement().unwrap();
    ntp_server.join().unwrap();
    assert_eq!(meas.stratum, 2);
    assert!(meas.offset_ms.abs() < 2000);

    // 3) Hostile ~/.curlrc with `retry = 2` MUST still send EXACTLY ONE POST!
    let fake_home = std::env::temp_dir().join(format!("om_curlrc_test_{}", Uuid::now_v7()));
    std::fs::create_dir_all(&fake_home).unwrap();
    std::fs::write(
        fake_home.join(".curlrc"),
        "retry = 2\nretry-delay = 0\nretry-all-errors\n",
    )
    .unwrap();

    let post_count = Arc::new(AtomicUsize::new(0));
    let http_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let http_addr = http_listener.local_addr().unwrap();
    let pc = Arc::clone(&post_count);
    let server_t = std::thread::spawn(move || {
        let _ = http_listener.set_nonblocking(true);
        let deadline = std::time::Instant::now() + StdDuration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if let Ok((mut stream, _)) = http_listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                pc.fetch_add(1, Ordering::SeqCst);
                let _ = stream.write_all(
                    b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 5\r\nConnection: close\r\n\r\nerror",
                );
            } else {
                std::thread::sleep(StdDuration::from_millis(10));
            }
        }
    });

    let prev_home = std::env::var_os("HOME");
    std::env::set_var("HOME", &fake_home);
    let curl = CurlHttpTransport::default();
    let resp = curl
        .execute(&HttpRequest {
            method: HttpMethod::Post,
            url: format!("http://{http_addr}/orders/regular"),
            headers: Vec::new(),
            form_body: vec![("quantity".into(), "1".into())],
            json_body: None,
        })
        .unwrap();
    if let Some(h) = prev_home {
        std::env::set_var("HOME", h);
    }
    server_t.join().unwrap();
    let _ = std::fs::remove_dir_all(&fake_home);
    assert_eq!(resp.status, 500);
    assert_eq!(
        post_count.load(Ordering::SeqCst),
        1,
        "hostile .curlrc retry=2 must never resend a POST order!"
    );

    // 4) CurlHttpTransport `globoff` prevents `[1001-1003]` URL range expansion (sends 1 request, not 3)!
    let glob_count = Arc::new(AtomicUsize::new(0));
    let glob_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let glob_addr = glob_listener.local_addr().unwrap();
    let gc = Arc::clone(&glob_count);
    let glob_server = std::thread::spawn(move || {
        let _ = glob_listener.set_nonblocking(true);
        let deadline = std::time::Instant::now() + StdDuration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if let Ok((mut stream, _)) = glob_listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                gc.fetch_add(1, Ordering::SeqCst);
                let _ = stream.write_all(
                    b"HTTP/1.1 400 Bad Request\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                );
            } else {
                std::thread::sleep(StdDuration::from_millis(10));
            }
        }
    });
    let glob_resp = curl
        .execute(&HttpRequest {
            method: HttpMethod::Delete,
            url: format!("http://{glob_addr}/orders/regular/[1001-1003]"),
            headers: Vec::new(),
            form_body: Vec::new(),
            json_body: None,
        })
        .unwrap();
    glob_server.join().unwrap();
    assert_eq!(glob_resp.status, 400);
    assert_eq!(
        glob_count.load(Ordering::SeqCst),
        1,
        "curl globoff must prevent [1001-1003] range expansion into 3 DELETEs!"
    );
}
