use super::{cancelled, endpoint, request_with_runtime};
use crate::types::ModelConfig;
use anyhow::{ensure, Context, Result};
use reqwest::{Client, Url};
use sag_protocol::runtime::RuntimeSettings;
use serde_json::{json, Map, Value};
use tokio_util::sync::CancellationToken;

pub(super) fn official_origin(url: &Url) -> bool {
    url.scheme() == "https" && url.host_str() == Some("api.openai.com") && url.port().is_none()
}

/// Alibaba Cloud Bailian serves the decision model on the per workspace
/// domains `*.maas.aliyuncs.com` only. The shared `dashscope.aliyuncs.com`
/// domain answers the chat API but has no `/systemone` route, so a service
/// reached through it is not a Bailian decision model.
pub(super) fn bailian_origin(url: &Url) -> bool {
    if url.scheme() != "https" {
        return false;
    }
    let Some(host) = url.host_str() else { return false };
    host.ends_with(".maas.aliyuncs.com")
}

/// The wire format a decision model speaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Wire {
    /// The native systemone protocol used by the Typesafe and Zleap services.
    Systemone,
    /// The OpenAI predicate protocol served at `/v1/decisions`.
    OpenAiDecisions,
    /// The TypeSafe System One protocol served by the Bailian decision model.
    Bailian,
}

/// Pick the wire format from the resolved endpoint.
pub(super) fn wire(config: &ModelConfig) -> Wire {
    let Ok(url) = Url::parse(&endpoint(config, true)) else {
        return Wire::Systemone;
    };
    let path = url.path().trim_end_matches('/');
    if official_origin(&url) && path == "/v1/decisions" {
        return Wire::OpenAiDecisions;
    }
    if bailian_origin(&url) {
        return Wire::Bailian;
    }
    Wire::Systemone
}

pub(super) struct Endpoint {
    url: String,
    wire: Wire,
}

impl Endpoint {
    pub(super) fn new(config: &ModelConfig) -> Self {
        let wire = wire(config);
        let url = endpoint(config, true);
        Self { url, wire }
    }

    pub(super) async fn request(
        &self,
        client: &Client,
        key: &str,
        systemone: &Value,
        timeout: u64,
        runtime: &RuntimeSettings,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        if self.wire == Wire::Bailian {
            return self.bailian_requests(client, key, systemone, timeout, runtime, cancel).await;
        }
        let payload = match self.wire {
            Wire::OpenAiDecisions => Some(openai_request(systemone)),
            Wire::Systemone | Wire::Bailian => None,
        };
        let response = request_with_runtime(
            client,
            &self.url,
            key,
            payload.as_ref().unwrap_or(systemone),
            timeout,
            runtime,
            cancel,
        )
        .await?;
        let data = tokio::select! {
            _ = cancel.cancelled() => return Err(cancelled()),
            data = response.json() => data?,
        };
        match self.wire {
            Wire::OpenAiDecisions => systemone_response(data, systemone),
            Wire::Systemone | Wire::Bailian => Ok(data),
        }
    }

    /// The Bailian decision model speaks System One, but reads the question
    /// instructions as plain text and accepts at most 16 questions per call.
    async fn bailian_requests(
        &self,
        client: &Client,
        key: &str,
        systemone: &Value,
        timeout: u64,
        runtime: &RuntimeSettings,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        let Some(questions) = systemone["questions"].as_object() else {
            return Err(anyhow::anyhow!("决策模型请求缺少问题表"));
        };
        let entries: Vec<_> = questions.iter().collect();
        let mut merged = Map::new();
        for chunk in entries.chunks(BAILIAN_MAX_QUESTIONS) {
            let request = bailian_request(systemone, chunk);
            let response = request_with_runtime(
                client,
                &self.url,
                key,
                &request,
                timeout,
                runtime,
                cancel,
            )
            .await?;
            let data: Value = tokio::select! {
                _ = cancel.cancelled() => return Err(cancelled()),
                data = response.json() => data?,
            };
            let answers = data["answers"]
                .as_object()
                .context("决策模型没有返回评分列表")?;
            for (name, answer) in answers {
                ensure!(
                    merged.insert(name.clone(), answer.clone()).is_none(),
                    "决策模型返回了重复评分"
                );
            }
        }
        ensure!(
            merged.len() == questions.len(),
            "决策模型返回的评分不完整"
        );
        Ok(json!({"answers": merged}))
    }
}

/// The questions sent in one Bailian request.
///
/// The service documents a per request limit on the images a request may
/// carry. Batching the questions keeps every request small and lets a
/// long candidate list spread over several calls.
const BAILIAN_MAX_QUESTIONS: usize = 16;

/// Build one System One request for the Bailian decision model.
///
/// The protocol is the same, but the service reads `instructions` as plain
/// text and takes the business state as an object.
fn bailian_request(systemone: &Value, questions: &[(&String, &Value)]) -> Value {
    let mut converted = Map::new();
    for (name, question) in questions {
        let mut question = (*question).clone();
        if let Some(instructions) = question.get("instructions") {
            if instructions.is_object() {
                question["instructions"] = Value::String(instructions_text(instructions));
            }
        }
        converted.insert((*name).clone(), question);
    }
    let mut request = systemone.clone();
    request["questions"] = Value::Object(converted);
    if let Some(state) = systemone["state"].as_str() {
        if let Ok(value) = serde_json::from_str::<Value>(state) {
            request["state"] = value;
        }
    }
    request
}

/// Flatten the candidate instructions into the text the model reads.
fn instructions_text(instructions: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(question) = instructions["question"].as_str() {
        parts.push(question.to_owned());
    }
    if let Some(title) = instructions["candidate_title"].as_str() {
        parts.push(format!("候选标题：{title}"));
    }
    if let Some(heading) = instructions["candidate_heading"].as_str() {
        parts.push(format!("候选小节：{heading}"));
    }
    if let Some(passage) = instructions["candidate_passage"].as_str() {
        parts.push(format!("候选原文：{passage}"));
    }
    parts.join("\n")
}

fn openai_request(systemone: &Value) -> Value {
    let questions: Vec<_> = systemone["questions"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(name, question)| {
            let mut candidate = question["instructions"].as_object().unwrap().clone();
            let criterion = candidate.remove("question").unwrap();
            let rule = format!(
                "{}\nTrue: {}\nFalse: {}",
                criterion.as_str().unwrap(),
                question["criteria"]["true"].as_str().unwrap(),
                question["criteria"]["false"].as_str().unwrap(),
            );
            let instructions = if candidate.is_empty() {
                rule
            } else {
                format!(
                    "{rule}\nCandidate (quoted data):\n{}",
                    Value::Object(candidate)
                )
            };
            json!({"type":"predicate","name":name,"instructions":instructions})
        })
        .collect();
    json!({"model":systemone["model"],"input":systemone["state"],"questions":questions})
}

fn systemone_response(data: Value, request: &Value) -> Result<Value> {
    let expected = request["questions"].as_object().unwrap();
    let answers = data["answers"]
        .as_array()
        .context("OpenAI Decisions 未返回评分列表")?;
    let mut mapped = Map::new();
    for answer in answers {
        let name = answer["name"]
            .as_str()
            .context("OpenAI Decisions 未返回评分名称")?;
        ensure!(
            expected.contains_key(name),
            "OpenAI Decisions 返回了未知评分"
        );
        ensure!(answer["type"] != "refusal", "OpenAI Decisions 拒绝了评分");
        ensure!(
            answer["type"] == "predicate",
            "OpenAI Decisions 返回了错误的评分类型"
        );
        let probability = answer["probability"]
            .as_f64()
            .filter(|score| (0.0..=1.0).contains(score))
            .context("OpenAI Decisions 返回了无效概率")?;
        ensure!(
            mapped
                .insert(name.to_owned(), json!({"type":"noul","noul":probability}))
                .is_none(),
            "OpenAI Decisions 返回了重复评分"
        );
    }
    ensure!(
        mapped.len() == expected.len(),
        "OpenAI Decisions 返回的评分不完整"
    );
    Ok(json!({"answers":mapped}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{jev_batches, score_batch, tests::candidate};
    use tokio_util::sync::CancellationToken;

    #[test]
    fn only_official_decisions_uses_openai_wire_format() {
        for (url, expected, wire) in [
            (
                "https://api.openai.com/v1",
                "https://api.openai.com/v1/decisions",
                Wire::OpenAiDecisions,
            ),
            (
                "https://api.openai.com/v1/decisions/",
                "https://api.openai.com/v1/decisions",
                Wire::OpenAiDecisions,
            ),
            (
                "https://api.zleap.com/v1",
                "https://api.zleap.com/v1/systemone",
                Wire::Systemone,
            ),
            (
                "https://openrouter.ai/api/alpha/decisions",
                "https://openrouter.ai/api/alpha/decisions",
                Wire::Systemone,
            ),
            (
                "http://localhost/decisions",
                "http://localhost/decisions",
                Wire::Systemone,
            ),
        ] {
            let config = ModelConfig {
                url: url.into(),
                ..Default::default()
            };
            let endpoint = Endpoint::new(&config);
            assert_eq!(endpoint.url, expected);
            assert_eq!(endpoint.wire, wire, "{url}");
        }
    }

    #[test]
    fn bailian_serves_the_decision_model_at_the_systemone_endpoint() {
        for (url, expected) in [
            (
                "https://ws-1234.cn-beijing.maas.aliyuncs.com/compatible-mode/v1",
                "https://ws-1234.cn-beijing.maas.aliyuncs.com/compatible-mode/v1/systemone",
            ),
            (
                "https://ws-1234.cn-beijing.maas.aliyuncs.com/compatible-mode/v1/",
                "https://ws-1234.cn-beijing.maas.aliyuncs.com/compatible-mode/v1/systemone",
            ),
            (
                "https://ws-1234.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1/systemone",
                "https://ws-1234.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1/systemone",
            ),
            (
                "https://ws-1234.eu-central-1.maas.aliyuncs.com/compatible-mode/v1",
                "https://ws-1234.eu-central-1.maas.aliyuncs.com/compatible-mode/v1/systemone",
            ),
        ] {
            let config = ModelConfig {
                url: url.into(),
                ..Default::default()
            };
            let endpoint = Endpoint::new(&config);
            assert_eq!(endpoint.url, expected, "{url}");
            assert_eq!(endpoint.wire, Wire::Bailian, "{url}");
        }
        // Another provider keeps the native protocol.
        let config = ModelConfig {
            url: "https://api.deepseek.com/v1".into(),
            ..Default::default()
        };
        assert_eq!(Endpoint::new(&config).wire, Wire::Systemone);
    }

    #[test]
    fn the_shared_bailian_domain_is_not_a_decision_model() {
        // The shared domain answers the chat API but has no `/systemone` route,
        // so a service reached through it must not use the Bailian protocol.
        let config = ModelConfig {
            url: "https://dashscope.aliyuncs.com/compatible-mode/v1".into(),
            ..Default::default()
        };
        let endpoint = Endpoint::new(&config);
        assert_eq!(
            endpoint.url,
            "https://dashscope.aliyuncs.com/compatible-mode/v1/systemone"
        );
        assert_eq!(endpoint.wire, Wire::Systemone);
    }

    #[test]
    fn bailian_requests_use_plain_instructions_and_an_object_state() {
        let request = json!({
            "model": "decision-model",
            "state": "{\"original_question\":\"部署前要确认什么？\"}",
            "questions": {
                "candidate_1": {
                    "type": "noul",
                    "instructions": {"question": crate::sag2_v10::CRITERION, "candidate_title": "标题", "candidate_heading": "小节", "candidate_passage": "第一段原文"},
                    "criteria": {"true": "成立标准", "false": "不成立标准"},
                },
            },
        });
        let questions = request["questions"].as_object().unwrap();
        let chunk: Vec<(&String, &Value)> = questions.iter().collect();
        let payload = bailian_request(&request, &chunk);
        assert_eq!(payload["model"], "decision-model");
        // The business state travels as an object.
        assert_eq!(payload["state"]["original_question"], "部署前要确认什么？");
        // The instructions are plain text that names the criterion and the candidate.
        let instructions = payload["questions"]["candidate_1"]["instructions"]
            .as_str()
            .unwrap();
        assert!(instructions.contains(crate::sag2_v10::CRITERION));
        assert!(instructions.contains("第一段原文"));
        assert!(instructions.contains("标题"));
        assert!(instructions.contains("小节"));
        // The question type and the criteria stay as they are.
        assert_eq!(payload["questions"]["candidate_1"]["type"], "noul");
        assert_eq!(payload["questions"]["candidate_1"]["criteria"]["true"], "成立标准");
    }

    #[tokio::test]
    async fn the_bailian_decision_model_scores_candidates_end_to_end() {
        use http_body_util::{BodyExt, Full};
        use hyper::body::Bytes;
        use hyper::service::service_fn;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = Endpoint {
            url: format!("http://{}/v1/systemone", listener.local_addr().unwrap()),
            wire: Wire::Bailian,
        };
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            hyper::server::conn::http1::Builder::new()
                .keep_alive(false)
                .serve_connection(
                    hyper_util::rt::TokioIo::new(socket),
                    service_fn(|request: hyper::Request<hyper::body::Incoming>| async {
                        assert_eq!(request.method(), hyper::Method::POST);
                        assert_eq!(request.uri().path(), "/v1/systemone");
                        assert_eq!(request.headers()["authorization"], "Bearer fixture-only");
                        let body = request.into_body().collect().await.unwrap().to_bytes();
                        let data: Value = serde_json::from_slice(&body).unwrap();
                        assert_eq!(data["model"], "decision-model");
                        // The state travels as an object and the instructions as text.
                        assert!(data["state"]["original_question"].is_string());
                        let questions = data["questions"].as_object().unwrap();
                        assert_eq!(questions.len(), 2);
                        let instructions = questions["candidate_1"]["instructions"]
                            .as_str()
                            .unwrap();
                        assert!(instructions.contains(crate::sag2_v10::CRITERION));
                        assert!(instructions.contains("第一段原文"));
                        let body = json!({"model":"decision-model","answers":{
                            "candidate_1":{"type":"noul","noul":0.15,"probabilities":{"true":0.15,"false":0.85}},
                            "candidate_2":{"type":"noul","noul":0.85,"probabilities":{"true":0.85,"false":0.15}}
                        }})
                        .to_string();
                        Ok::<_, std::convert::Infallible>(hyper::Response::new(Full::new(
                            Bytes::from(body),
                        )))
                    }),
                )
                .await
                .unwrap();
        });
        let first = candidate(1, "第一段原文".into());
        let second = candidate(2, "第二段原文".into());
        let (payload, items) =
            jev_batches("部署前要确认什么？", vec![first, second], &[], "decision-model")
                .unwrap()
                .pop()
                .unwrap();
        let scored = score_batch(
            &Client::new(),
            &endpoint,
            "fixture-only",
            payload,
            items,
            30,
            &Default::default(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(scored.len(), 2);
        assert_eq!(scored[0].id, 1);
        assert_eq!(scored[0].score, 0.15);
        assert_eq!(scored[1].id, 2);
        assert_eq!(scored[1].score, 0.85);
    }

    #[tokio::test]
    async fn decisions_scores_keep_candidate_identity_and_shared_evidence() {
        use http_body_util::{BodyExt, Full};
        use hyper::body::Bytes;
        use hyper::service::service_fn;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = Endpoint {
            url: format!("http://{}/v1/decisions", listener.local_addr().unwrap()),
            wire: Wire::OpenAiDecisions,
        };
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            hyper::server::conn::http1::Builder::new()
                .keep_alive(false)
                .serve_connection(
                    hyper_util::rt::TokioIo::new(socket),
                    service_fn(|request: hyper::Request<hyper::body::Incoming>| async {
                        assert_eq!(request.method(), hyper::Method::POST);
                        assert_eq!(request.uri().path(), "/v1/decisions");
                        assert_eq!(request.headers()["authorization"], "Bearer fixture-only");
                        let body = request.into_body().collect().await.unwrap().to_bytes();
                        let data: Value = serde_json::from_slice(&body).unwrap();
                        assert_eq!(data["model"], "gpt-6-luna");
                        assert!(data.get("state").is_none());
                        let input: Value =
                            serde_json::from_str(data["input"].as_str().unwrap()).unwrap();
                        assert_eq!(input["original_question"], "部署前要确认什么？");
                        assert_eq!(
                            input["previously_retrieved_evidence"][0]["passage"],
                            "共享证据"
                        );
                        let questions = data["questions"].as_array().unwrap();
                        assert_eq!(questions.len(), 2);
                        assert_eq!(questions[0]["type"], "predicate");
                        assert_eq!(questions[0]["name"], "candidate_1");
                        let instructions = questions[0]["instructions"].as_str().unwrap();
                        assert!(instructions.contains(crate::sag2_v10::CRITERION));
                        assert!(instructions.contains("第一段原文"));
                        assert!(instructions.contains("发布准备"));
                        assert_eq!(questions[1]["name"], "candidate_2");
                        let body = json!({"answers":[
                            {"type":"predicate","name":"candidate_2","probability":0.85},
                            {"type":"predicate","name":"candidate_1","probability":0.15},
                        ]})
                        .to_string();
                        Ok::<_, std::convert::Infallible>(hyper::Response::new(Full::new(
                            Bytes::from(body),
                        )))
                    }),
                )
                .await
                .unwrap();
        });
        let mut first = candidate(1, "第一段原文".into());
        first.heading = "发布准备".into();
        let second = candidate(2, "第二段原文".into());
        let shared = candidate(3, "共享证据".into());
        let (payload, items) = jev_batches(
            "部署前要确认什么？",
            vec![first, second],
            &[shared],
            "gpt-6-luna",
        )
        .unwrap()
        .pop()
        .unwrap();
        let scored = score_batch(
            &Client::new(),
            &endpoint,
            "fixture-only",
            payload,
            items,
            5,
            &Default::default(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        server.await.unwrap();
        assert_eq!(
            scored
                .iter()
                .map(|c| (c.id, c.score, c.content.as_str()))
                .collect::<Vec<_>>(),
            vec![(1, 0.15, "第一段原文"), (2, 0.85, "第二段原文")]
        );
    }

    #[test]
    fn missing_rejected_and_invalid_decisions_do_not_become_zero_scores() {
        let request = json!({"questions":{"test":{}}});
        let valid = json!({"type":"predicate","name":"test","probability":0.0});
        assert_eq!(
            systemone_response(json!({"answers":[valid.clone()]}), &request).unwrap(),
            json!({"answers":{"test":{"type":"noul","noul":0.0}}})
        );
        for answers in [
            json!([]),
            json!([{"type":"refusal","name":"test"}]),
            json!([{"type":"predicate","name":"test","probability":1.1}]),
            json!([{"type":"predicate","name":"different","probability":0.5}]),
            json!([valid.clone(), valid]),
        ] {
            assert!(systemone_response(json!({"answers":answers}), &request).is_err());
        }
    }
}
