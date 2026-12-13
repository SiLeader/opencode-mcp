use local_agent_mcp::opencode::{Client, ModelRef, SessionSpec};
use serde_json::json;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{body_json, header, method, path},
};

fn client(server: &MockServer) -> Client {
    Client::new(server.uri().parse().unwrap(), "fixture".into()).unwrap()
}

#[tokio::test]
async fn missing_operations_and_redirects_fail_closed() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/openapi.json"))
        .and(header("Authorization", "Basic b3BlbmNvZGU6Zml4dHVyZQ=="))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"paths": {"/api/session": {"post": {}}}})),
        )
        .expect(1)
        .mount(&server)
        .await;
    assert_eq!(
        client(&server).check_operations().await.unwrap_err().code,
        "API_INCOMPATIBLE"
    );

    server.reset().await;
    Mock::given(method("GET"))
        .and(path("/openapi.json"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", "/leak"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/leak"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    assert_eq!(
        client(&server).check_operations().await.unwrap_err().code,
        "API_INCOMPATIBLE"
    );
}

#[tokio::test]
async fn unknown_prompt_response_is_reconciled_without_a_second_post() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/session/ses_fixture"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data":{
            "id":"ses_fixture", "location": {"directory":"/fixture"},
            "model":{"providerID":"local","id":"coder"}, "agent":"worker"
        }})))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/session/ses_fixture/prompt"))
        .and(body_json(json!({"id":"msg_fixture","text":"fixture"})))
        .respond_with(ResponseTemplate::new(503))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/session/ses_fixture/inbox"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"data":[{"id":"msg_fixture"}]})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let spec = SessionSpec {
        id: "ses_fixture".into(),
        directory: "/fixture".into(),
        title: "fixture".into(),
        agent: "worker".into(),
        model: ModelRef {
            provider_id: "local".into(),
            id: "coder".into(),
        },
        permissions: vec![],
    };
    client(&server)
        .submit(&spec, "msg_fixture", "fixture")
        .await
        .unwrap();
}
