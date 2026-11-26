use std::convert::Infallible;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::http::StatusCode;
use tokio::sync::mpsc;
use tokio_stream::StreamExt;

use super::{CancelOnDrop, HttpObservation, QueuedReply, receive_observed_body, worker_response};
use crate::agent_verification::{
    AgentVerification, AgentVerificationStatus as Status, Failure, SettledRequest,
    TerminalEvidence, terminal_record,
};
use crate::cancel::CancelToken;
use crate::gateway::{JsonReply, MAX_INBOUND_BODY, Reply};
use crate::request_context::RequestContext;

fn observation() -> (Arc<AgentVerification>, u64, HttpObservation) {
    let tracker = Arc::new(AgentVerification::default());
    let id = tracker.begin("codex").unwrap();
    let ticket = tracker
        .ticket("codex", "POST", "/v1/responses", Instant::now())
        .unwrap();
    (
        Arc::clone(&tracker),
        id,
        HttpObservation::new(tracker, ticket),
    )
}

#[tokio::test(start_paused = true)]
async fn authenticated_upload_refusals_report_a_closed_result() {
    let root = CancelToken::root();
    let (_sender, receiver) = mpsc::channel::<Result<Bytes, Infallible>>(1);
    for (body, status, reason) in [
        (
            Body::from(vec![b'x'; MAX_INBOUND_BODY + 1]),
            StatusCode::PAYLOAD_TOO_LARGE,
            Failure::BodyTooLarge,
        ),
        (
            Body::from_stream(tokio_stream::iter([
                Ok(Bytes::from_static(b"{")),
                Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof)),
            ])),
            StatusCode::BAD_REQUEST,
            Failure::Cancelled,
        ),
        (
            Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(receiver)),
            StatusCode::REQUEST_TIMEOUT,
            Failure::UploadTimeout,
        ),
    ] {
        let ctx = RequestContext::new(&root, Duration::from_secs(5), Duration::from_secs(1));
        let (tracker, id, observation) = observation();
        let result = receive_observed_body(&ctx, body, &mut Some(observation)).await;
        assert_eq!(result.unwrap_err(), status);
        assert_eq!(
            tracker.status("codex", id, Instant::now()),
            Status::Failed { reason }
        );
    }
}

#[tokio::test]
async fn response_body_drop_cannot_verify_queued_terminal_output() {
    for streaming in [true, false] {
        for consume_terminal in [true, false] {
            let (tracker, id, observation) = observation();
            let (delivery, publish) = observation.response_delivery();
            let (tx, rx) = mpsc::channel(2);
            let first = if streaming {
                tx.try_send(QueuedReply {
                    reply: Reply::Chunk("first frame\n\n".to_owned()),
                    terminal: None,
                })
                .ok()
                .unwrap();
                tx.try_send(QueuedReply {
                    reply: Reply::Chunk("terminal frame\n\n".to_owned()),
                    terminal: Some(TerminalEvidence::StreamComplete),
                })
                .ok()
                .unwrap();
                Reply::BeginStream
            } else {
                Reply::BeginJson(JsonReply {
                    status: 200,
                    body: "{}".to_owned(),
                })
            };
            let result = Status::Succeeded {
                request_id: "req_fixture".to_owned(),
                upstream: "served".to_owned(),
                model: "served-model".to_owned(),
                used_alternate_target: true,
            };
            let publish_after_consumption = if consume_terminal {
                Some(publish)
            } else {
                assert!(
                    publish
                        .send(SettledRequest::from_record(&terminal_record()))
                        .is_ok()
                );
                None
            };
            drop(tx);
            let token = CancelToken::root();
            let response = worker_response(
                Some(QueuedReply {
                    reply: first,
                    terminal: (!streaming).then_some(TerminalEvidence::BufferedComplete),
                }),
                rx,
                Some(CancelOnDrop(token.child())),
                "/v1/responses",
                &token,
                Some(delivery),
            );
            let mut body = response.into_body().into_data_stream();
            assert_eq!(tracker.status("codex", id, Instant::now()), Status::Waiting);
            if streaming {
                assert!(body.next().await.unwrap().is_ok());
            }
            assert_eq!(tracker.status("codex", id, Instant::now()), Status::Waiting);
            if consume_terminal {
                assert!(body.next().await.unwrap().is_ok());
            }
            // Codex can drop the body here without polling for HTTP EOF.
            drop(body);
            if let Some(publish) = publish_after_consumption {
                assert!(
                    publish
                        .send(SettledRequest::from_record(&terminal_record()))
                        .is_ok()
                );
            }
            let status = tokio::time::timeout(Duration::from_secs(1), async {
                loop {
                    let status = tracker.status("codex", id, Instant::now());
                    if status != Status::Waiting {
                        break status;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("transport outcome must publish");
            assert_eq!(
                status,
                if consume_terminal {
                    result
                } else {
                    Status::Failed {
                        reason: Failure::Cancelled,
                    }
                },
            );
        }
    }
}
