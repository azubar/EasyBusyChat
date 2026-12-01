use super::*;
use std::collections::VecDeque;
use std::sync::Mutex;

struct FakeTransport {
    responses: Mutex<VecDeque<ApiResponse>>,
    requests: Mutex<Vec<(String, String, Option<Value>)>>,
    direct_chat_lookups: bool,
}

impl FakeTransport {
    fn new(responses: Vec<ApiResponse>) -> Self {
        Self {
            responses: Mutex::new(responses.into()),
            requests: Mutex::new(Vec::new()),
            direct_chat_lookups: false,
        }
    }
}

impl ApiTransport for FakeTransport {
    fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<ApiResponse, ApiFailure> {
        // The direct GET /chat/{contactId} shortcut is answered with 404 unless a test opts
        // in, so scripted scans keep their original order.
        if method == "GET"
            && path.contains("/chat/")
            && !path.ends_with("/members")
            && !self.direct_chat_lookups
        {
            return Ok(ApiResponse {
                status: 404,
                body: json!({"code":"ItemNotFound"}),
            });
        }
        self.requests
            .lock()
            .unwrap()
            .push((method.to_string(), path.to_string(), body.cloned()));
        Ok(self.responses.lock().unwrap().pop_front().unwrap())
    }
}

fn payload() -> ResolveIdentityPayload {
    ResolveIdentityPayload {
        provider: "telegram".to_string(),
        account_id: "account-1".to_string(),
        identity: IdentityPayload {
            identity_type: "phone".to_string(),
            value: "+380501234567".to_string(),
        },
        contact_name: "Ivan Petrenko".to_string(),
        chat_type: 0,
    }
}

fn client(responses: Vec<ApiResponse>) -> EasyBusyApiClient<FakeTransport> {
    EasyBusyApiClient {
        config: ChatConfig {
            company_id: "company-1".to_string(),
            access_token: "secret".to_string(),
            api_base_url: "https://api.easy-busy.cloud".to_string(),
            generation: 1,
            chat_menu_actions: None,
            web_plugin_settings: None,
        },
        transport: FakeTransport::new(responses),
    }
}

#[test]
fn existing_contact_is_reused_without_create_request() {
    let client = client(vec![ApiResponse {
        status: 200,
        body: json!([{
            "id": "10",
            "provider": "telegram",
            "accountId": "account-1",
            "phoneNumber": "+380 50 123-45-67"
        }]),
    }]);
    let result = client.ensure_contact(&payload()).unwrap();
    assert_eq!(result["contactCreated"], false);
    assert_eq!(result["contact"]["id"], "10");
    assert_eq!(client.transport.requests.lock().unwrap().len(), 1);
}

#[test]
fn missing_contact_is_created_once() {
    let client = client(vec![
        ApiResponse {
            status: 200,
            body: json!([]),
        },
        ApiResponse {
            status: 200,
            body: json!({
                "id": "11",
                "provider": "telegram",
                "accountId": "account-1",
                "phoneNumber": "+380501234567"
            }),
        },
    ]);
    let result = client.ensure_contact(&payload()).unwrap();
    assert_eq!(result["contactCreated"], true);
    let requests = client.transport.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].2.as_ref().unwrap()["id"], "");
}

#[test]
fn missing_contact_name_defaults_to_identity_like_phone_chat() {
    let client = client(vec![ok(json!([])), ok(json!({"id":"11"}))]);
    let mut payload = payload();
    payload.contact_name.clear();
    assert_eq!(
        client.ensure_contact(&payload).unwrap()["contactCreated"],
        true
    );
    let requests = client.transport.requests.lock().unwrap();
    assert_eq!(
        requests[1].2.as_ref().unwrap()["firstName"],
        "+380501234567"
    );
}

#[test]
fn duplicate_contacts_return_identity_conflict() {
    let client = client(vec![ApiResponse {
        status: 200,
        body: json!([
            {"id":"10","provider":"telegram","accountId":"account-1","phoneNumber":"+380501234567"},
            {"id":"11","provider":"telegram","accountId":"account-1","phoneNumber":"+380501234567"}
        ]),
    }]);
    assert_eq!(
        client.ensure_contact(&payload()).unwrap_err().code,
        "contact_identity_conflict"
    );
}

#[test]
fn existing_chat_is_reused() {
    let client = client(vec![
        ApiResponse {
            status: 200,
            body: json!([{"id":"10","provider":"telegram","accountId":"account-1","phoneNumber":"+380501234567"}]),
        },
        ApiResponse {
            status: 200,
            body: json!([{"id":77,"provider":"telegram","accountId":"account-1","contactId":"10","chatType":0}]),
        },
    ]);
    let result = client.resolve_chat(&payload()).unwrap();
    assert_eq!(result["chatCreated"], false);
    assert_eq!(result["chat"]["id"], 77);
}

#[test]
fn missing_chat_is_created() {
    let client = client(vec![
        ApiResponse {
            status: 200,
            body: json!([{"id":"10","provider":"telegram","accountId":"account-1","phoneNumber":"+380501234567"}]),
        },
        ApiResponse {
            status: 200,
            body: json!([]),
        },
        ApiResponse {
            status: 200,
            body: json!({"id":78,"contactId":10,"chatType":0}),
        },
    ]);
    let result = client.resolve_chat(&payload()).unwrap();
    assert_eq!(result["chatCreated"], true);
    assert_eq!(result["chat"]["id"], 78);
}

#[test]
fn unsupported_chat_type_never_reaches_transport() {
    let client = client(vec![]);
    let mut payload = payload();
    payload.chat_type = 2;
    assert_eq!(
        client.resolve_chat(&payload).unwrap_err().code,
        "invalid_chat_type"
    );
    assert!(client.transport.requests.lock().unwrap().is_empty());
}

#[test]
fn provider_and_account_scope_prevent_false_contact_match() {
    let client = client(vec![
        ApiResponse {
            status: 200,
            body: json!([{"id":"wrong","provider":"viber","accountId":"account-2","phoneNumber":"+380501234567"}]),
        },
        ApiResponse {
            status: 200,
            body: json!({"id":"created","provider":"telegram","accountId":"account-1","phoneNumber":"+380501234567"}),
        },
    ]);
    assert_eq!(
        client.ensure_contact(&payload()).unwrap()["contact"]["id"],
        "created"
    );
}

#[test]
fn base_url_parser_supports_api_prefix_and_custom_port() {
    let parsed = ParsedBaseUrl::parse("https://localhost:8443/chats").unwrap();
    assert!(parsed.secure);
    assert_eq!(parsed.host, "localhost");
    assert_eq!(parsed.port, 8443);
    assert_eq!(parsed.request_path("/v1/test"), "/chats/v1/test");
}

#[test]
fn expired_control_never_starts_transport() {
    let control = OperationControl::new(std::time::Duration::ZERO);
    assert_eq!(control.checkpoint().unwrap_err().code, "api_timeout");
}

#[test]
fn cancellation_after_lookup_prevents_contact_post() {
    struct CancelAfterGet {
        control: OperationControl,
        requests: Mutex<Vec<String>>,
    }
    impl ApiTransport for CancelAfterGet {
        fn checkpoint(&self) -> Result<(), ApiFailure> {
            self.control.checkpoint()
        }
        fn request(
            &self,
            method: &str,
            _: &str,
            _: Option<&Value>,
        ) -> Result<ApiResponse, ApiFailure> {
            self.requests.lock().unwrap().push(method.into());
            self.control.cancel();
            Ok(ApiResponse {
                status: 200,
                body: json!([]),
            })
        }
    }
    let client = EasyBusyApiClient {
        config: client(vec![]).config,
        transport: CancelAfterGet {
            control: OperationControl::new(std::time::Duration::from_secs(25)),
            requests: Mutex::new(vec![]),
        },
    };
    assert_eq!(
        client.ensure_contact(&payload()).unwrap_err().code,
        "api_cancelled"
    );
    assert_eq!(*client.transport.requests.lock().unwrap(), vec!["GET"]);
}

#[test]
fn chat_lookup_failure_preserves_created_legacy_contact() {
    let client = client(vec![
        ApiResponse {
            status: 200,
            body: json!([]),
        },
        ApiResponse {
            status: 200,
            body: json!({"id":10}),
        },
        ApiResponse {
            status: 503,
            body: Value::Null,
        },
    ]);
    let error = client.resolve_chat(&legacy_payload()).unwrap_err();
    assert_eq!(error.code, "api_server_error");
    let partial = error.partial_result.unwrap();
    assert_eq!(partial["contact"]["id"], 10);
    assert_eq!(partial["contactCreated"], true);
    assert_eq!(partial["opened"], false);
}

#[test]
fn non_json_http_error_keeps_status_classification() {
    for (status, code) in [
        (401, "api_unauthorized"),
        (429, "api_rate_limited"),
        (503, "api_server_error"),
    ] {
        assert_eq!(
            ensure_success(&ApiResponse {
                status,
                body: Value::Null
            })
            .unwrap_err()
            .code,
            code
        );
    }
}
fn contact(id: &str) -> Value {
    json!({"id":id,"provider":"telegram","accountId":"account-1","phoneNumber":"+380501234567"})
}
fn legacy_payload() -> ResolveIdentityPayload {
    let mut p = payload();
    p.provider = "EchatViber".into();
    p
}
fn legacy_contact(id: &str) -> Value {
    let mut c = contact(id);
    c["provider"] = json!("EchatViber");
    c
}
fn ok(body: Value) -> ApiResponse {
    ApiResponse { status: 200, body }
}

#[test]
fn new_phone_contact_is_posted_with_empty_id_never_an_invented_one() {
    let c = client(vec![ok(json!([])), ok(json!({"id":"5001"}))]);
    assert_eq!(
        c.ensure_contact(&payload()).unwrap()["contact"]["id"],
        "5001"
    );
    let r = c.transport.requests.lock().unwrap();
    assert_eq!(r.len(), 2);
    assert!(!r.iter().any(|r| r.1.contains("isGlobal")));
    let posted = r[1].2.as_ref().unwrap();
    assert_eq!(posted["id"], "");
    assert_eq!(posted["phoneNumber"], "+380501234567");
    assert_eq!(posted["firstName"], "Ivan");
}
#[test]
fn new_contact_and_chat_use_provider_id_then_returned_contact_id() {
    let c = client(vec![
        ok(json!([])),
        ok(legacy_contact("202")),
        ok(json!([])),
        ok(json!({"id":"303","chatType":"User"})),
    ]);
    let result = c.resolve_chat(&legacy_payload()).unwrap();
    assert_eq!(result["opened"], false);
    assert_eq!(result["contactCreated"], true);
    assert_eq!(result["chatCreated"], true);
    let r = c.transport.requests.lock().unwrap();
    assert_eq!(r.len(), 4);
    assert_eq!(r[1].2.as_ref().unwrap()["id"], "");
    assert_eq!(r[1].2.as_ref().unwrap()["userName"], Value::Null);
    assert_eq!(r[1].2.as_ref().unwrap()["type"], "User");
    assert_eq!(r[3].2.as_ref().unwrap()["contactId"], 202);
    assert_eq!(r[3].2.as_ref().unwrap()["users"][0]["contactId"], 202);
    assert_eq!(r[3].2.as_ref().unwrap()["chatType"], "User");
    assert!(!r[2].1.contains("Query="));
}
#[test]
fn contact_pagination_is_scoped_and_exhausted_before_creation() {
    let page = (0..100)
        .map(|i| json!({"id":i,"phoneNumber":"12345"}))
        .collect::<Vec<_>>();
    let c = client(vec![ok(json!(page)), ok(json!([contact("10")]))]);
    let result = c.ensure_contact(&payload()).unwrap();
    assert_eq!(result["contactCreated"], false);
    let r = c.transport.requests.lock().unwrap();
    assert_eq!(r.len(), 2);
    assert!(r[0].1.contains("provider=telegram&accountId=account-1"));
    assert!(r[1].1.contains("skip=100"));
}
#[test]
fn chat_pagination_avoids_full_text_filter_and_reuses_second_page() {
    let page = (0..100)
        .map(|i| json!({"id":i,"chatType":"Group","phoneNumber":"+380501234567"}))
        .collect::<Vec<_>>();
    let c = client(vec![
        ok(json!([contact("10")])),
        ok(json!(page)),
        ok(
            json!([{"id":"77","chatType":"User","phoneNumber":"+380501234567","title":"Customer","lastMessageText":"Hello"}]),
        ),
    ]);
    let result = c.resolve_chat(&payload()).unwrap();
    assert_eq!(result["chatCreated"], false);
    assert_eq!(result["chat"]["id"], "77");
    let r = c.transport.requests.lock().unwrap();
    assert!(r[2].1.contains("Offset=100"));
    assert!(r.iter().all(|r| r.0 == "GET"));
}
#[test]
fn lookup_limit_blocks_creation_and_missing_types_remain_backward_compatible() {
    let pages = (0..MAX_LOOKUP_PAGES)
        .map(|_| {
            ok(json!((0..100)
                .map(|i| json!({"id":i,"phoneNumber":"123"}))
                .collect::<Vec<_>>()))
        })
        .collect();
    let c = client(pages);
    assert_eq!(
        c.ensure_contact(&payload()).unwrap_err().code,
        "api_lookup_incomplete"
    );
    assert!(c
        .transport
        .requests
        .lock()
        .unwrap()
        .iter()
        .all(|r| r.0 == "GET"));
    assert!(chat_matches(
        &json!({"id":77,"contactId":"10"}),
        &contact("10"),
        &payload()
    ));
}
#[test]
fn phones_usernames_and_string_types_match_without_group_false_positive() {
    let mut p = payload();
    p.identity.value = "380501234567".into();
    assert!(contact_matches(&contact("10"), &p));
    assert!(!chat_matches(
        &json!({"id":77,"chatType":"Group","phoneNumber":"380501234567"}),
        &contact("10"),
        &p
    ));
    assert!(!chat_matches(
        &json!({"id":77,"chatType":"Unexpected","phoneNumber":"380501234567"}),
        &contact("10"),
        &p
    ));
    p.identity.identity_type = "username".into();
    p.identity.value = "audit_user".into();
    assert!(chat_matches(
        &json!({"id":77,"chatType":"User","username":"@Audit_User"}),
        &contact("10"),
        &p
    ));
}
#[test]
fn malformed_contact_and_chat_results_are_uncertain_not_successful() {
    let c = client(vec![ok(json!([])), ok(json!({}))]);
    let e = c.ensure_contact(&payload()).unwrap_err();
    assert_eq!(e.code, "api_invalid_response");
    assert_eq!(e.partial_result.unwrap()["outcomeUnknown"], true);
    let c = client(vec![
        ok(json!([contact("10")])),
        ok(json!([])),
        ok(json!({})),
    ]);
    let e = c.resolve_chat(&payload()).unwrap_err();
    let p = e.partial_result.unwrap();
    assert_eq!(p["outcomeUnknown"], true);
    assert_eq!(p["contactCreated"], false);
    assert_eq!(p["opened"], false);
}
#[test]
fn invalid_contact_id_never_becomes_null_in_chat_post() {
    let c = client(vec![
        ok(json!([legacy_contact("not-an-int64")])),
        ok(json!([])),
    ]);
    let e = c.resolve_chat(&legacy_payload()).unwrap_err();
    assert_eq!(e.code, "api_contact_id_invalid");
    assert_eq!(e.partial_result.unwrap()["opened"], false);
    assert!(c
        .transport
        .requests
        .lock()
        .unwrap()
        .iter()
        .all(|r| r.0 == "GET"));
}
#[test]
fn api_details_and_partial_contact_survive_chat_failure_with_redaction() {
    let c = client(vec![
        ok(json!([contact("10")])),
        ok(json!([])),
        ApiResponse {
            status: 400,
            body: json!({"code":"InvalidData","codeNumber":2,"message":"The Id field is required. secret","detailCode":"SessionNotReady","errors":{"Id":["Required"]}}),
        },
    ]);
    let e = c.resolve_chat(&payload()).unwrap_err();
    assert!(e.message.contains("The Id field is required."));
    assert!(!e.message.contains("secret"));
    let r = e.partial_result.unwrap();
    assert_eq!(r["apiError"]["httpStatus"], 400);
    assert_eq!(r["apiError"]["code"], "InvalidData");
    assert_eq!(r["contact"]["id"], "10");
    assert_eq!(r["opened"], false);
}
#[test]
fn authorization_auto_keeps_jwt_and_explicit_bearer_and_supports_api_tokens() {
    assert_eq!(authorization_value("opaque-api-token"), "opaque-api-token");
    assert_eq!(
        authorization_value("eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.sig"),
        "Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.sig"
    );
    assert_eq!(authorization_value("Bearer token"), "Bearer token");
    assert_eq!(authorization_value("bearer token"), "Bearer token");
    assert_eq!(authorization_value("тест"), "тест");
}
#[test]
fn explicitly_prefixed_token_is_redacted_even_when_server_echoes_only_its_value() {
    let clean = sanitize_error(
        &json!({"message":"Echo opaque-value"}),
        "Bearer opaque-value",
        0,
    );
    assert!(!clean.to_string().contains("opaque-value"));
}

#[test]
#[allow(clippy::single_element_loop)]
fn telegram_phone_chat_without_contact_never_requires_provider_contact_id() {
    for provider in ["Telegram"] {
        let mut p = payload();
        p.provider = provider.into();
        p.identity.value = "+380665801283".into();
        let c = client(vec![
            ok(json!([])),
            ok(json!([])),
            ok(json!({"id":"900","chatType":"User"})),
            ok(json!([{"id":"901","phoneNumber":"380665801283"}])),
        ]);
        let result = c
            .resolve_chat(&p)
            .expect("phone chat must not require a contact ID");
        assert_eq!(result["chatCreated"], true);
        assert_eq!(result["contactCreated"], true);
        assert_eq!(result["contact"]["id"], "901");
        assert_eq!(result["opened"], false);
        let r = c.transport.requests.lock().unwrap();
        assert_eq!(r.len(), 4);
        assert_eq!(r[2].0, "POST");
        assert_eq!(
            r[2].1,
            format!("/chats/v1/{provider}/company-1/account/account-1/chat")
        );
        assert_eq!(
            r[2].2,
            Some(json!({"chatType":"User","users":[{"phoneNumber":"+380665801283"}]}))
        );
        assert!(!r
            .iter()
            .any(|r| r.1.contains("isGlobal") || r.1.ends_with("/contact")));
    }
}

#[test]
fn phone_chat_accepts_an_existing_nonnumeric_contact_id_without_sending_it() {
    let c = client(vec![
        ok(json!([contact("provider-specific-id")])),
        ok(json!([])),
        ok(json!({"id":"900"})),
    ]);
    assert_eq!(c.resolve_chat(&payload()).unwrap()["chatCreated"], true);
    let r = c.transport.requests.lock().unwrap();
    assert_eq!(
        r[2].2,
        Some(json!({"chatType":"User","users":[{"phoneNumber":"+380501234567"}]}))
    );
}

#[test]
fn phone_chat_is_reused_even_when_company_contact_is_missing() {
    let c = client(vec![
        ok(json!([])),
        ok(json!([{"id":"900","chatType":"User","phoneNumber":"380501234567"}])),
        ok(json!([])),
        ok(json!([])),
    ]);
    let result = c.resolve_chat(&payload()).unwrap();
    assert_eq!(result["chatCreated"], false);
    assert_eq!(result["contactResolved"], false);
    assert!(c
        .transport
        .requests
        .lock()
        .unwrap()
        .iter()
        .all(|r| r.0 == "GET"));
}

#[test]
fn successful_phone_chat_survives_contact_metadata_failure_without_retry() {
    for response in [
        ok(json!([])),
        ApiResponse {
            status: 503,
            body: json!({"message":"Metadata unavailable"}),
        },
    ] {
        let c = client(vec![
            ok(json!([])),
            ok(json!([])),
            ok(json!({"id":"900"})),
            response,
            ok(json!([])),
        ]);
        let result = c.resolve_chat(&payload()).unwrap();
        assert_eq!(result["chat"]["id"], "900");
        assert_eq!(result["chatCreated"], true);
        assert_eq!(result["contactCreated"], false);
        assert_eq!(result["contactResolved"], false);
        assert_eq!(
            c.transport
                .requests
                .lock()
                .unwrap()
                .iter()
                .filter(|r| r.0 == "POST")
                .count(),
            1
        );
    }
}

#[test]
fn phone_chat_failure_keeps_api_detail_and_does_not_claim_contact_creation() {
    let c = client(vec![
        ok(json!([])),
        ok(json!([])),
        ApiResponse {
            status: 400,
            body: json!({"code":"InvalidData","message":"Phone cannot be resolved"}),
        },
    ]);
    let error = c.resolve_chat(&payload()).unwrap_err();
    assert_eq!(error.code, "api_validation_failed");
    assert!(error.message.contains("Phone cannot be resolved"));
    let partial = error.partial_result.unwrap();
    assert_eq!(partial["apiError"]["httpStatus"], 400);
    assert_eq!(partial["contactCreated"], false);
    assert_eq!(partial["opened"], false);
    assert_eq!(c.transport.requests.lock().unwrap().len(), 3);
}

#[test]
fn phone_chat_invalid_post_response_requires_reconciliation() {
    let c = client(vec![ok(json!([])), ok(json!([])), ok(json!({}))]);
    let error = c.resolve_chat(&payload()).unwrap_err();
    assert_eq!(error.code, "api_invalid_response");
    let partial = error.partial_result.unwrap();
    assert_eq!(partial["outcomeUnknown"], true);
    assert_eq!(partial["reconcileBeforeRetry"], true);
    assert_eq!(partial["opened"], false);
    assert_eq!(c.transport.requests.lock().unwrap().len(), 3);
}

#[test]
fn username_creation_keeps_the_provider_contact_id_contract() {
    let mut username = payload();
    username.identity.identity_type = "username".into();
    username.identity.value = "some_user".into();
    {
        let p = username;
        let c = client(vec![ok(json!([])), ok(json!([]))]);
        assert_eq!(
            c.resolve_chat(&p).unwrap_err().code,
            "contact_id_unresolved"
        );
        assert!(c
            .transport
            .requests
            .lock()
            .unwrap()
            .iter()
            .all(|r| r.0 == "GET"));
    }
}

#[test]
fn telegram_contact_is_registered_after_chat_using_member_id_and_real_username() {
    let c = client(vec![
        ok(json!([])),
        ok(json!([])),
        ok(json!({"id":"700","chatType":"User","username":"actual_user"})),
        ok(json!([])),
        ok(json!([{"id":"800","type":"User","userName":"actual_user"}])),
        ok(json!({"id":"801","phoneNumber":"+380501234567","userName":"actual_user"})),
    ]);
    let result = c.resolve_chat(&payload()).unwrap();
    assert_eq!(result["contactCreated"], true);
    assert_eq!(result["contact"]["id"], "801");
    let r = c.transport.requests.lock().unwrap();
    assert_eq!(
        r[2].2.as_ref().unwrap(),
        &json!({"chatType":"User","users":[{"phoneNumber":"+380501234567"}]})
    );
    assert!(r[4].1.ends_with("/chat/700/members"));
    let posted = r[5].2.as_ref().unwrap();
    assert_eq!(posted["id"], "800");
    assert_eq!(posted["firstName"], "Ivan");
    assert_eq!(posted["lastName"], "Petrenko");
    assert_eq!(posted["userName"], "actual_user");
    assert_eq!(posted["phoneNumber"], "+380501234567");
}

#[test]
fn saved_contact_username_reuses_phone_chat_without_any_post() {
    let mut contact = contact("800");
    contact["userName"] = json!("actual_user");
    let c = client(vec![
        ok(json!([contact])),
        ok(json!([{"id":"700","chatType":"User","username":"actual_user"}])),
    ]);
    let result = c.resolve_chat(&payload()).unwrap();
    assert_eq!(result["chatCreated"], false);
    assert_eq!(result["contactCreated"], false);
    assert!(c
        .transport
        .requests
        .lock()
        .unwrap()
        .iter()
        .all(|r| r.0 == "GET"));
}

#[test]
fn registration_failure_preserves_created_chat_and_safe_error_details() {
    for response in [
        ApiResponse {
            status: 400,
            body: json!({"code":"InvalidData","message":"Contact denied secret"}),
        },
        ok(json!({})),
    ] {
        let c = client(vec![
            ok(json!([])),
            ok(json!([])),
            ok(json!({"id":"700","chatType":"User"})),
            ok(json!([])),
            ok(json!([{"id":"800","type":"User"}])),
            response,
        ]);
        let result = c.resolve_chat(&payload()).unwrap();
        assert_eq!(result["chat"]["id"], "700");
        assert_eq!(result["chatCreated"], true);
        assert_eq!(result["contactCreated"], false);
        assert_eq!(result["contactResolved"], false);
        assert!(!result.to_string().contains("secret"));
        assert!(result["contactLookupWarning"]["details"].is_object());
        assert_eq!(
            c.transport
                .requests
                .lock()
                .unwrap()
                .iter()
                .filter(|r| r.0 == "POST")
                .count(),
            2
        );
    }
}

#[test]
fn ambiguous_members_do_not_produce_a_guessed_contact_id() {
    let c = client(vec![
        ok(json!([])),
        ok(json!([])),
        ok(json!({"id":"700","chatType":"User"})),
        ok(json!([])),
        ok(json!([{"id":"800","type":"User"},{"id":"801","type":"User"}])),
    ]);
    let result = c.resolve_chat(&payload()).unwrap();
    assert_eq!(
        result["contactLookupWarning"]["code"],
        "contact_id_unresolved"
    );
    assert_eq!(result["chatCreated"], true);
    assert_eq!(
        c.transport
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.0 == "POST")
            .count(),
        1
    );
}

#[test]
fn viber_user_chat_without_phone_reuses_actual_contact_id_without_post() {
    let mut p = payload();
    p.provider = "ViberPersonal".into();
    let existing = json!({"id":"800","provider":"ViberPersonal","accountId":"account-1","phoneNumber":"380501234567"});
    let c = client(vec![
        ok(json!([existing])),
        ok(
            json!([{"id":"800","provider":"ViberPersonal","accountId":"account-1","chatType":"User"}]),
        ),
        ok(json!({"id":"800","chatType":"User"})),
    ]);
    let result = c.resolve_chat(&p).unwrap();
    assert_eq!(
        result["chatCreated"], false,
        "existing Viber User chat must not be recreated just because phoneNumber is omitted"
    );
    assert_eq!(c.transport.requests.lock().unwrap().len(), 2);
    let contact = json!({"id":"800"});
    for chat in [
        json!({"id":"800","chatType":"Group"}),
        json!({"id":"800","chatType":"User","accountId":"other-account"}),
        json!({"id":"800","chatType":"User","provider":"Telegram"}),
    ] {
        assert!(!chat_matches(&chat, &contact, &p));
    }
}

#[test]
fn viber_phone_creation_preserves_a_trusted_existing_contact_id() {
    struct ViberTransport {
        requests: Mutex<Vec<(String, Option<Value>)>>,
    }
    impl ApiTransport for ViberTransport {
        fn request(
            &self,
            method: &str,
            path: &str,
            body: Option<&Value>,
        ) -> Result<ApiResponse, ApiFailure> {
            self.requests
                .lock()
                .unwrap()
                .push((path.into(), body.cloned()));
            if path.contains("/contacts?") {
                return Ok(ok(
                    json!([{"id":"800","provider":"ViberPersonal","accountId":"account-1","phoneNumber":"380501234567"}]),
                ));
            }
            if path.contains("/chats?") {
                return Ok(ok(json!([])));
            }
            if method == "GET" && path.contains("/chat/800") {
                return Ok(ApiResponse {
                    status: 404,
                    body: json!({"code":"ItemNotFound"}),
                });
            }
            assert_eq!(method, "POST");
            assert!(path.ends_with("/chat"));
            Ok(if body.unwrap().get("contactId") == Some(&json!(800)) {
                ok(json!({"id":"900","chatType":"User"}))
            } else {
                ApiResponse {
                    status: 404,
                    body: json!({"code":"ItemNotFound","message":"Contact not found"}),
                }
            })
        }
    }
    let c = EasyBusyApiClient {
        config: client(vec![]).config,
        transport: ViberTransport {
            requests: Mutex::new(vec![]),
        },
    };
    let mut p = payload();
    p.provider = "ViberPersonal".into();
    let result = c
        .resolve_chat(&p)
        .expect("Viber must retain the contact ID actually returned by API");
    assert_eq!(result["chatCreated"], true);
    assert_eq!(result["contactCreated"], false);
    let r = c.transport.requests.lock().unwrap();
    assert_eq!(r.len(), 4);
    assert!(r[1].0.ends_with("/chat/800"));
    let body = r[3].1.as_ref().unwrap();
    assert_eq!(body["contactId"], 800);
    assert_eq!(body["users"][0]["contactId"], 800);
    assert_eq!(body["users"][0]["phoneNumber"], "+380501234567");
    assert!(!r
        .iter()
        .any(|r| r.0.contains("isGlobal") || r.0.ends_with("/contact")));
}
#[test]
fn new_viber_phone_creates_contact_like_web_app_then_chat_with_returned_id() {
    let mut p = payload();
    p.provider = "ViberPersonal".into();
    p.identity.value = "+380996861827".into();
    p.contact_name = "+380996861827".into();
    let c = client(vec![
        ok(json!([])),
        ok(json!([])),
        ok(json!({"id":"380996861827","phoneNumber":"380996861827","type":"User"})),
        ok(json!({"id":"380996861827","chatType":"User"})),
    ]);
    let result = c.resolve_chat(&p).unwrap();
    assert_eq!(result["contactCreated"], true);
    assert_eq!(result["contactCreationSource"], "contact_before_chat");
    assert_eq!(result["chatCreated"], true);
    assert_eq!(result["contactResolved"], true);
    let r = c.transport.requests.lock().unwrap();
    assert_eq!(r.len(), 4);
    assert!(r[2]
        .1
        .ends_with("/ViberPersonal/company-1/account/account-1/contact"));
    let contact = r[2].2.as_ref().unwrap();
    assert_eq!(contact["id"], "");
    assert_eq!(contact["phoneNumber"], "+380996861827");
    let chat = r[3].2.as_ref().unwrap();
    assert_eq!(chat["contactId"], 380996861827i64);
    assert_eq!(chat["users"][0]["contactId"], 380996861827i64);
    assert_eq!(chat["users"][0]["phoneNumber"], "+380996861827");
}

#[test]
fn viber_contact_post_failure_never_attempts_phone_only_chat() {
    let mut p = payload();
    p.provider = "ViberPersonal".into();
    let c = client(vec![
        ok(json!([])),
        ok(json!([])),
        ApiResponse {
            status: 400,
            body: json!({"code":"InvalidData","message":"Contact rejected"}),
        },
    ]);
    let e = c.resolve_chat(&p).unwrap_err();
    assert_eq!(e.code, "api_validation_failed");
    let partial = e.partial_result.unwrap();
    assert_eq!(partial["contactCreated"], false);
    assert_eq!(partial["opened"], false);
    assert_eq!(c.transport.requests.lock().unwrap().len(), 3);
}

#[test]
fn known_contact_chat_is_found_directly_without_paging_chats() {
    let mut p = payload();
    p.provider = "ViberPersonal".into();
    let mut c = client(vec![
        ok(
            json!([{"id":"800","provider":"ViberPersonal","accountId":"account-1","phoneNumber":"380501234567"}]),
        ),
        ok(
            json!({"id":"800","provider":"ViberPersonal","accountId":"account-1","chatType":"User"}),
        ),
    ]);
    c.transport.direct_chat_lookups = true;
    let result = c.resolve_chat(&p).unwrap();
    assert_eq!(result["chatCreated"], false);
    let r = c.transport.requests.lock().unwrap();
    assert_eq!(r.len(), 2);
    assert!(r[1].1.ends_with("/chat/800"));
    assert!(!r.iter().any(|r| r.1.contains("/chats?")));
}

#[test]
fn repeated_page_is_reported_instead_of_scanning_until_deadline() {
    let page = || {
        ok(json!((0..100)
            .map(|i| json!({"id":i,"phoneNumber":"123"}))
            .collect::<Vec<_>>()))
    };
    let c = client(vec![page(), page()]);
    assert_eq!(
        c.ensure_contact(&payload()).unwrap_err().code,
        "api_lookup_incomplete"
    );
    assert_eq!(c.transport.requests.lock().unwrap().len(), 2);
}

#[test]
fn conflict_on_contact_post_reuses_the_concurrently_created_contact() {
    let c = client(vec![
        ok(json!([])),
        ApiResponse {
            status: 409,
            body: json!({"code":"Conflict"}),
        },
        ok(json!([contact("77")])),
    ]);
    let result = c.ensure_contact(&payload()).unwrap();
    assert_eq!(result["contactCreated"], false);
    assert_eq!(result["contact"]["id"], "77");
}

#[test]
fn viber_chat_carrying_phone_only_as_username_is_reused() {
    let mut p = payload();
    p.provider = "ViberPersonal".into();
    assert!(chat_matches(
        &json!({"id":"5","chatType":"User","username":"+380501234567"}),
        &Value::Null,
        &p
    ));
    p.identity.identity_type = "username".into();
    p.identity.value = "someone".into();
    assert_eq!(
        client(vec![]).resolve_chat(&p).unwrap_err().code,
        "invalid_identity"
    );
}

fn webhook_payload(method: &str, account: &str) -> WebhookPayload {
    WebhookPayload {
        method: method.into(),
        account_id: account.into(),
        url: None,
        bearer_token: None,
    }
}

fn requests_of(c: &EasyBusyApiClient<FakeTransport>) -> Vec<(String, String, Option<Value>)> {
    c.transport.requests.lock().unwrap().clone()
}

#[test]
fn webhook_get_200_is_loaded_and_sanitized() {
    let c = client(vec![ok(json!({
        "url": "https://hooks.example.test/in",
        "bearerToken": "hook-secret",
        "hasBearerToken": true,
        "nested": {"clientSecret": "x", "AccessToken": "y", "keep": 1},
        "list": [{"refresh_token": "z", "id": 2}]
    }))]);
    let outcome = c.webhook(&webhook_payload("GET", "")).unwrap();
    assert_eq!(outcome.code, "webhook_loaded");
    assert_eq!(outcome.result["configured"], true);
    assert_eq!(outcome.result["scope"], "company");
    assert!(outcome.result["accountId"].is_null());
    let webhook = &outcome.result["webhook"];
    assert_eq!(webhook["url"], "https://hooks.example.test/in");
    assert_eq!(webhook["hasBearerToken"], true);
    assert!(webhook.get("bearerToken").is_none());
    assert_eq!(webhook["nested"], json!({"keep": 1}));
    assert_eq!(webhook["list"], json!([{"id": 2}]));
    assert!(!outcome.result.to_string().contains("hook-secret"));
    let requests = requests_of(&c);
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].0, "GET");
    assert_eq!(requests[0].1, "/chats/v1/company-1/webhook");
    assert!(requests[0].2.is_none());
}

#[test]
fn webhook_get_passes_status_fields_and_never_the_token() {
    let c = client(vec![ok(json!({
        "url": "https://hooks.example.test/in", "enabled": true,
        "createdAt": "2026-10-01T10:00:00Z", "updatedAt": "2026-10-02T10:00:00Z",
        "lastSuccessAt": "2026-10-03T10:00:00Z", "lastFailureAt": null,
        "lastError": "HTTP 500", "consecutiveFailures": 2, "hasBearerToken": true,
        "token": "hook-secret", "bearerToken": "hook-secret"
    }))]);
    let webhook = c.webhook(&webhook_payload("GET", "")).unwrap().result["webhook"].clone();
    for key in [
        "enabled",
        "createdAt",
        "updatedAt",
        "lastSuccessAt",
        "lastFailureAt",
        "lastError",
        "consecutiveFailures",
        "hasBearerToken",
    ] {
        assert!(webhook.get(key).is_some(), "{key}");
    }
    assert!(webhook.get("token").is_none());
    assert!(!webhook.to_string().contains("hook-secret"));
}

#[test]
fn webhook_get_empty_200_is_not_reported_as_not_configured() {
    // Live 2026-10-29: an invalid token gets an empty 200 from the production API.
    // Since 0.7.1 that is reported exactly like a 401.
    let c = client(vec![ok(Value::Null)]);
    let error = c.webhook(&webhook_payload("get", "")).unwrap_err();
    assert_eq!(error.code, "api_unauthorized");
    assert_eq!(error.partial_result.unwrap()["apiError"]["httpStatus"], 200);
}

#[test]
fn empty_200_is_unauthorized_only_where_json_is_required() {
    // Identity lookups need a JSON list.
    let c = client(vec![ok(Value::Null)]);
    assert_eq!(
        c.ensure_contact(&payload()).unwrap_err().code,
        "api_unauthorized"
    );
    // Contact creation needs the created contact.
    let c = client(vec![ok(json!([])), ok(Value::Null)]);
    assert_eq!(
        c.ensure_contact(&payload()).unwrap_err().code,
        "api_unauthorized"
    );
    // Providers need the provider list.
    let c = client(vec![ok(Value::Null)]);
    assert_eq!(c.unread_counts().unwrap_err().code, "api_unauthorized");
    // Saving a draft answers MessageDraftModel.
    let c = client(vec![ok(Value::Null)]);
    assert_eq!(
        c.set_draft(&draft("hello")).unwrap_err().code,
        "api_unauthorized"
    );
    // DELETE and webhook POST/DELETE legitimately answer without a body.
    let c = client(vec![ok(Value::Null)]);
    assert_eq!(c.set_draft(&draft("")).unwrap().code, "draft_cleared");
    let c = client(vec![ok(Value::Null)]);
    assert_eq!(
        c.webhook(&webhook_payload("DELETE", "")).unwrap().code,
        "webhook_deleted"
    );
    let mut post = webhook_payload("POST", "");
    post.url = Some("https://hooks.example.test/a".into());
    let c = client(vec![ok(Value::Null)]);
    assert_eq!(c.webhook(&post).unwrap().code, "webhook_saved");
    // 204 is never "unauthorized".
    let c = client(vec![ApiResponse {
        status: 204,
        body: Value::Null,
    }]);
    assert_eq!(c.set_draft(&draft("x")).unwrap().code, "draft_saved");
}

fn draft(text: &str) -> DraftPayload {
    DraftPayload {
        provider: "Telegram".into(),
        account_id: "acc-1".into(),
        chat_id: "-100500".into(),
        text: text.into(),
    }
}

#[test]
fn draft_post_and_delete_use_only_the_draft_endpoint() {
    let c = client(vec![ok(json!({"text": "hello", "updatedAt": 1}))]);
    let saved = c.set_draft(&draft("hello")).unwrap();
    assert_eq!(saved.code, "draft_saved");
    assert_eq!(
        saved.result,
        json!({"provider":"Telegram","accountId":"acc-1","chatId":"-100500","cleared":false})
    );
    let c2 = client(vec![ApiResponse {
        status: 204,
        body: Value::Null,
    }]);
    let cleared = c2.set_draft(&draft("")).unwrap();
    assert_eq!(cleared.code, "draft_cleared");
    assert_eq!(cleared.result["cleared"], true);
    let path = "/chats/v1/Telegram/company-1/account/acc-1/chat/-100500/message/draft";
    let post = requests_of(&c);
    assert_eq!(post.len(), 1);
    assert_eq!(post[0].0, "POST");
    assert_eq!(post[0].1, path);
    assert_eq!(post[0].2, Some(json!({"text": "hello"})));
    let delete = requests_of(&c2);
    assert_eq!(delete.len(), 1);
    assert_eq!(
        (delete[0].0.as_str(), delete[0].1.as_str()),
        ("DELETE", path)
    );
    assert!(delete[0].2.is_none());
    // Never a message/send endpoint and the result never carries the text.
    for (_, path, _) in post.iter().chain(delete.iter()) {
        assert!(path.ends_with("/message/draft"), "{path}");
    }
    assert!(!saved.result.to_string().contains("hello"));
}

#[test]
fn draft_errors_never_echo_the_text_and_invalid_input_sends_nothing() {
    let c = client(vec![ApiResponse {
        status: 400,
        body: json!({"message": "bad private-text", "errors": {"text": ["private-text"]}}),
    }]);
    let error = c.set_draft(&draft("private-text")).unwrap_err();
    assert_eq!(error.code, "api_validation_failed");
    assert!(!error.message.contains("private-text"));
    assert!(!error
        .partial_result
        .unwrap()
        .to_string()
        .contains("private-text"));
    let c = client(vec![]);
    for (provider, account, chat, text, code) in [
        ("Tele/gram", "a", "1", "x", "invalid_provider"),
        ("", "a", "1", "x", "invalid_provider"),
        ("Telegram", "a b", "1", "x", "invalid_account_id"),
        ("Telegram", "a", "1/2", "x", "invalid_chat_selection"),
        ("Telegram", "a", "x", "x", "invalid_chat_selection"),
        ("Telegram", "a", "1", "a\u{0}b", "invalid_draft_text"),
    ] {
        let payload = DraftPayload {
            provider: provider.into(),
            account_id: account.into(),
            chat_id: chat.into(),
            text: text.into(),
        };
        assert_eq!(
            c.set_draft(&payload).unwrap_err().code,
            code,
            "{provider} {account} {chat}"
        );
    }
    let long = "Я".repeat(4097);
    assert_eq!(
        c.set_draft(&draft(&long)).unwrap_err().code,
        "invalid_draft_text"
    );
    assert!(requests_of(&c).is_empty());
    assert!(!format!("{:?}", draft("private-text")).contains("private-text"));
}

#[test]
fn unread_counts_use_providers_get_and_keep_only_whitelisted_fields() {
    let c = client(vec![ok(json!([
        {"provider":"Telegram","totalUnreadChatCount":1,
         "accounts":[{"unreadChatCount":1,"id":"guid-1","name":"EasyBusy T1","identifier":"380755950157",
                      "accessToken":"tok","webhookSecret":"s"}],
         "acceptedFileTypes":["*"],"canCreateChat":true,"canReplyToMessage":true},
        {"provider":"ViberPersonal = 11","accounts":[
            {"unreadChatCount":2,"id":"guid-2","status":"Active","name":"V\u{7}1"},
            {"unreadChatCount":3,"id":"guid-3","name":null}]},
        {"provider":"WhatsApp","totalUnreadChatCount":0,"accounts":null},
        "garbage"
    ]))]);
    let result = c.unread_counts().unwrap();
    assert_eq!(
        result,
        json!({
            "totalUnreadChatCount": 6,
            "providers": [
                {"provider":"Telegram","totalUnreadChatCount":1},
                {"provider":"ViberPersonal","totalUnreadChatCount":5},
                {"provider":"WhatsApp","totalUnreadChatCount":0}
            ],
            "accounts": [
                {"provider":"Telegram","accountId":"guid-1","unreadChatCount":1,"name":"EasyBusy T1","identifier":"380755950157"},
                {"provider":"ViberPersonal","accountId":"guid-2","unreadChatCount":2,"name":"V1","status":"Active"},
                {"provider":"ViberPersonal","accountId":"guid-3","unreadChatCount":3}
            ]
        })
    );
    let text = result.to_string().to_ascii_lowercase();
    assert!(!text.contains("token") && !text.contains("secret") && !text.contains("tok\""));
    let requests = requests_of(&c);
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].0, "GET");
    assert_eq!(requests[0].1, "/chats/v1/company-1/providers");
    assert!(requests[0].2.is_none());

    let c = client(vec![ok(json!({"items": []}))]);
    assert_eq!(c.unread_counts().unwrap_err().code, "api_invalid_response");
    let c = client(vec![ApiResponse {
        status: 401,
        body: Value::Null,
    }]);
    assert_eq!(c.unread_counts().unwrap_err().code, "api_unauthorized");
    let c = client(vec![ok(json!([]))]);
    assert_eq!(
        c.unread_counts().unwrap(),
        json!({"totalUnreadChatCount":0,"providers":[],"accounts":[]})
    );
}

#[test]
#[allow(clippy::single_element_loop)]
fn webhook_get_204_is_not_configured_with_account_scope() {
    for response in [ApiResponse {
        status: 204,
        body: Value::Null,
    }] {
        let c = client(vec![response]);
        let outcome = c.webhook(&webhook_payload("get", " acc-1 ")).unwrap();
        assert_eq!(outcome.code, "webhook_not_configured");
        assert_eq!(
            outcome.result,
            json!({"configured": false, "scope": "account", "accountId": "acc-1"})
        );
        assert_eq!(
            requests_of(&c)[0].1,
            "/chats/v1/company-1/account/acc-1/webhook"
        );
    }
}

#[test]
fn webhook_post_sends_url_and_optional_bearer_token() {
    let c = client(vec![ok(
        json!({"url": "https://hooks.example.test/a", "bearerToken": "t1"}),
    )]);
    let mut p = webhook_payload("POST", "acc_2");
    p.url = Some("https://hooks.example.test/a".into());
    p.bearer_token = Some("t1".into());
    let outcome = c.webhook(&p).unwrap();
    assert_eq!(outcome.code, "webhook_saved");
    assert_eq!(outcome.result["configured"], true);
    assert_eq!(outcome.result["scope"], "account");
    assert_eq!(
        outcome.result["webhook"],
        json!({"url": "https://hooks.example.test/a"})
    );
    let requests = requests_of(&c);
    assert_eq!(requests[0].0, "POST");
    assert_eq!(requests[0].1, "/chats/v1/company-1/account/acc_2/webhook");
    assert_eq!(
        requests[0].2,
        Some(json!({"url": "https://hooks.example.test/a", "bearerToken": "t1"}))
    );

    for token in [None, Some(String::new())] {
        let c = client(vec![ApiResponse {
            status: 204,
            body: Value::Null,
        }]);
        let mut p = webhook_payload("POST", "");
        p.url = Some("https://hooks.example.test/b?x=1".into());
        p.bearer_token = token;
        let outcome = c.webhook(&p).unwrap();
        assert_eq!(outcome.code, "webhook_saved");
        assert!(outcome.result["webhook"].is_null());
        assert_eq!(outcome.result["scope"], "company");
        let requests = requests_of(&c);
        assert_eq!(requests[0].1, "/chats/v1/company-1/webhook");
        assert_eq!(
            requests[0].2,
            Some(json!({"url": "https://hooks.example.test/b?x=1"}))
        );
    }
}

#[test]
fn webhook_delete_reports_deleted() {
    let c = client(vec![ApiResponse {
        status: 204,
        body: Value::Null,
    }]);
    let outcome = c.webhook(&webhook_payload("DELETE", "")).unwrap();
    assert_eq!(outcome.code, "webhook_deleted");
    assert_eq!(
        outcome.result,
        json!({"configured": false, "scope": "company", "accountId": null})
    );
    let requests = requests_of(&c);
    assert_eq!(requests[0].0, "DELETE");
    assert_eq!(requests[0].1, "/chats/v1/company-1/webhook");
    assert!(requests[0].2.is_none());
}

#[test]
fn webhook_company_id_is_path_encoded() {
    let mut c = client(vec![ApiResponse {
        status: 204,
        body: Value::Null,
    }]);
    c.config.company_id = "co/1 x".into();
    c.webhook(&webhook_payload("GET", "acc-1")).unwrap();
    assert_eq!(
        requests_of(&c)[0].1,
        "/chats/v1/co%2F1%20x/account/acc-1/webhook"
    );
}

#[test]
fn webhook_401_maps_to_unauthorized_without_leaking_bearer_token() {
    let c = client(vec![ApiResponse {
        status: 401,
        body: json!({"message": "bad hook-secret", "errors": {"bearerToken": ["hook-secret"]}}),
    }]);
    let mut p = webhook_payload("POST", "");
    p.url = Some("https://hooks.example.test/a".into());
    p.bearer_token = Some("hook-secret".into());
    let error = c.webhook(&p).unwrap_err();
    assert_eq!(error.code, "api_unauthorized");
    assert!(!error.message.contains("hook-secret"));
    let partial = error.partial_result.unwrap();
    assert_eq!(partial["apiError"]["httpStatus"], 401);
    assert!(!partial.to_string().contains("hook-secret"));
}

#[test]
fn invalid_webhook_input_is_rejected_before_any_request() {
    let too_long = format!("https://hooks.example.test/{}", "a".repeat(2048));
    for url in [
        None,
        Some(""),
        Some("http://hooks.example.test/a"),
        Some("https://"),
        Some("https:///path"),
        Some("https://:443/path"),
        Some("https://hooks.example.test/a b"),
        Some("https://hooks.example.test/\"a"),
        Some("https://hooks.example.test/'a"),
        Some("https://hooks.example.test/\u{0007}"),
        Some("ftp://hooks.example.test/a"),
        Some(too_long.as_str()),
    ] {
        let c = client(vec![]);
        let mut p = webhook_payload("POST", "");
        p.url = url.map(str::to_string);
        assert_eq!(
            c.webhook(&p).unwrap_err().code,
            "api_validation_failed",
            "{url:?}"
        );
        assert!(requests_of(&c).is_empty());
    }
    let c = client(vec![]);
    let mut p = webhook_payload("POST", "");
    p.url = Some("https://hooks.example.test/a".into());
    for token in ["a\nb".to_string(), "x".repeat(4097)] {
        p.bearer_token = Some(token);
        assert_eq!(c.webhook(&p).unwrap_err().code, "api_validation_failed");
    }
    let long_account = "a".repeat(101);
    for (method, account) in [
        ("PUT", ""),
        ("GET", "bad/id"),
        ("DELETE", long_account.as_str()),
    ] {
        assert_eq!(
            c.webhook(&webhook_payload(method, account))
                .unwrap_err()
                .code,
            "api_validation_failed"
        );
    }
    assert!(requests_of(&c).is_empty());
    assert!(validate_webhook_url("HTTPS://Hooks.Example.test:8443/x").is_ok());
}

#[test]
fn webhook_payload_debug_never_prints_url_or_token() {
    let mut p = webhook_payload("POST", "acc");
    p.url = Some("https://hooks.example.test/private".into());
    p.bearer_token = Some("hook-secret".into());
    let text = format!("{p:?}");
    assert!(!text.contains("hooks.example.test"));
    assert!(!text.contains("hook-secret"));
}

#[test]
fn token_with_surrounding_spaces_is_redacted_in_every_form() {
    let clean = sanitize_error(
        &json!({"message":"Echo opaque-value-123 and Bearer opaque-value-123", "n": ["  x"]}),
        "  Bearer opaque-value-123 ",
        0,
    );
    let text = clean.to_string();
    assert!(!text.contains("opaque-value-123"), "{text}");
    let clean = sanitize_error(&json!("raw opaque-value-123"), " opaque-value-123\n", 0);
    assert_eq!(clean, json!("raw <REDACTED>"));
}

#[test]
fn very_short_secrets_do_not_mangle_error_text() {
    assert_eq!(
        sanitize_error(&json!("a bad request"), "a", 0),
        json!("a bad request")
    );
    assert_eq!(redact_secret("Bearer abc", "Bearer abc", 4), "<REDACTED>");
    assert_eq!(redact_secret("x abc y", "Bearer abc", 4), "x abc y");
    assert_eq!(redact_secret("text", "", 4), "text");
    assert_eq!(redact_secret("text", "   ", 1), "text");
}

#[test]
fn short_draft_text_is_not_masked_in_errors() {
    let c = client(vec![ApiResponse {
        status: 422,
        body: json!({"message": "ok is not a valid draft", "errors": {"text": ["ok"]}}),
    }]);
    let error = c.set_draft(&draft("ok")).unwrap_err();
    assert_eq!(error.code, "api_validation_failed");
    assert!(
        error.message.contains("ok is not a valid draft"),
        "{}",
        error.message
    );
    assert!(!error
        .partial_result
        .unwrap()
        .to_string()
        .contains("REDACTED"));
}

#[test]
fn long_draft_text_is_masked_in_errors() {
    let c = client(vec![ApiResponse {
        status: 422,
        body: json!({"message": "Rejected: private draft text", "errors": {"text": ["private draft text"]}}),
    }]);
    let error = c.set_draft(&draft("private draft text")).unwrap_err();
    assert!(
        !error.message.contains("private draft text"),
        "{}",
        error.message
    );
    assert!(!error
        .partial_result
        .unwrap()
        .to_string()
        .contains("private draft text"));
}

fn local_transport(port: u16, token: &str, timeout: std::time::Duration) -> WinHttpTransport {
    WinHttpTransport {
        base: ParsedBaseUrl::parse(&format!("http://127.0.0.1:{port}")).unwrap(),
        access_token: token.to_string(),
        control: std::sync::Arc::new(OperationControl::new(timeout)),
    }
}

#[test]
fn token_with_control_characters_never_reaches_the_network() {
    for token in ["abc\r\nX-Injected: 1", "abc\ndef", "abc\u{0}def"] {
        // Port 9 (discard): the request must fail before any connection attempt.
        let transport = local_transport(9, token, std::time::Duration::from_secs(5));
        let error = transport.request("GET", "/x", None).unwrap_err();
        assert_eq!(error.code, "api_unauthorized");
        assert!(!error.message.contains("abc"));
    }
    assert!(header_safe_token("Bearer eyJ.abc.def"));
    assert!(!header_safe_token("a\tb"));
}

#[test]
fn cancel_closes_the_registered_request_handle_exactly_once() {
    let control = OperationControl::new(std::time::Duration::from_secs(25));
    // Handle 0 is never passed to WinHttpCloseHandle, so only the bookkeeping is exercised.
    assert!(control.attach_request(0).unwrap());
    assert!(!control.attach_request(0).unwrap(), "one request at a time");
    control.cancel();
    assert_eq!(control.detach_request(), None, "cancel took and closed it");
    assert_eq!(control.attach_request(0).unwrap_err().code, "api_cancelled");
    let control = OperationControl::new(std::time::Duration::from_secs(25));
    assert!(control.attach_request(0).unwrap());
    assert_eq!(control.detach_request(), Some(0));
    control.cancel();
}

#[test]
fn tls_failures_name_tls12_when_it_could_not_be_enabled() {
    let plain = super::winhttp::failure_from_win32("WinHttpSendRequest failed", 12175, false);
    assert_eq!(plain.code, "api_tls_error");
    assert!(!plain.message.contains("TLS 1.2"));
    let hinted = super::winhttp::failure_from_win32("WinHttpSendRequest failed", 12175, true);
    assert_eq!(hinted.code, "api_tls_error");
    assert!(hinted.message.contains("KB3140245"), "{}", hinted.message);
    let reset = super::winhttp::failure_from_win32("WinHttpSendRequest failed", 12030, true);
    assert_eq!(reset.code, "api_network_error");
    assert!(reset.message.contains("TLS 1.2"));
    let dns = super::winhttp::failure_from_win32("WinHttpSendRequest failed", 12007, true);
    assert!(!dns.message.contains("TLS 1.2"));
    assert_eq!(
        super::winhttp::failure_from_win32("x", 12002, false).code,
        "api_timeout"
    );
}

#[test]
fn base_url_renders_absolute_urls_for_proxy_lookup() {
    let parsed = ParsedBaseUrl::parse("https://api.easy-busy.cloud").unwrap();
    assert_eq!(
        parsed.url(&parsed.request_path("/chats/v1/x")),
        "https://api.easy-busy.cloud:443/chats/v1/x"
    );
    let parsed = ParsedBaseUrl::parse("http://[::1]:8080/p").unwrap();
    assert_eq!(
        parsed.url(&parsed.request_path("/a")),
        "http://[::1]:8080/p/a"
    );
}

/// Reads one HTTP request head from a loopback test client.
fn read_request_head(stream: &mut std::net::TcpStream) -> String {
    use std::io::Read;
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if stream.read(&mut byte).unwrap_or(0) == 0 {
            break;
        }
        head.push(byte[0]);
    }
    String::from_utf8_lossy(&head).into_owned()
}

#[test]
fn redirects_are_not_followed_with_the_authorization_header() {
    use std::io::Write;
    let target = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    target.set_nonblocking(true).unwrap();
    let target_port = target.local_addr().unwrap().port();
    let origin = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let origin_port = origin.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = origin.accept().unwrap();
        let head = read_request_head(&mut stream);
        let response = format!(
            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{target_port}/steal\r\n\
             Content-Length: 0\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(response.as_bytes()).unwrap();
        head
    });
    let transport = local_transport(
        origin_port,
        "opaque-api-token",
        std::time::Duration::from_secs(20),
    );
    let response = transport.request("GET", "/v1/x", None).unwrap();
    assert_eq!(response.status, 302);
    assert!(server
        .join()
        .unwrap()
        .contains("Authorization: opaque-api-token"));
    assert!(
        target.accept().is_err(),
        "the redirect target must not be contacted"
    );
    assert_eq!(
        ensure_success(&response).unwrap_err().code,
        "api_invalid_response"
    );
}

#[test]
fn cancel_aborts_a_request_blocked_on_the_response() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (accepted_tx, accepted_rx) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        read_request_head(&mut stream);
        accepted_tx.send(()).unwrap();
        // Never answer; keep the connection open until the client goes away.
        let _ = read_request_head(&mut stream);
    });
    let transport = local_transport(port, "opaque-api-token", std::time::Duration::from_secs(25));
    let control = transport.control.clone();
    std::thread::spawn(move || {
        accepted_rx.recv().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(200));
        control.cancel();
    });
    let started = std::time::Instant::now();
    let error = transport
        .request("POST", "/v1/x", Some(&json!({"a":1})))
        .unwrap_err();
    assert_eq!(error.code, "api_cancelled", "{}", error.message);
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
    assert_eq!(error.partial_result.unwrap()["outcomeUnknown"], true);
    server.join().unwrap();
}
