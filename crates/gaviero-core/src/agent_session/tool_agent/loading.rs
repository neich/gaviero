//! Waiting for a llama-server that is still loading its model.
//!
//! A socket-activated server is started by the first request and then needs
//! tens of seconds, or minutes for a large model, before it answers: until
//! then every request gets HTTP 503 "Loading model". That is not a failure of
//! the turn, so the turn waits for it, says so, and can be cancelled.

use std::pin::Pin;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use futures::Stream;
use tokio_util::sync::CancellationToken;

use crate::observer::AcpObserver;

use super::client::{ApiFailure, DeepseekClient};
use super::{ApiClient, ApiEvent, ApiRequest};

/// How long to wait for a model to load, and how often to ask.
#[derive(Clone, Debug)]
pub(crate) struct LoadWait {
    pub poll: Duration,
    pub limit: Duration,
}

impl Default for LoadWait {
    fn default() -> Self {
        Self {
            poll: Duration::from_secs(2),
            limit: Duration::from_secs(300),
        }
    }
}

/// Return once the server has its model, at once when it already does.
///
/// `Err` is the text the turn ends with: the wait took longer than
/// `wait.limit`, or it was cancelled.
pub(crate) async fn wait_until_loaded(
    client: &dyn ApiClient,
    observer: &dyn AcpObserver,
    cancel: &CancellationToken,
    wait: &LoadWait,
) -> Result<(), String> {
    wait_since(client, observer, cancel, wait, Instant::now()).await
}

/// [`wait_until_loaded`] with the limit counted from `since`.
async fn wait_since(
    client: &dyn ApiClient,
    observer: &dyn AcpObserver,
    cancel: &CancellationToken,
    wait: &LoadWait,
    since: Instant,
) -> Result<(), String> {
    let mut waited = false;
    loop {
        let loading = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(CANCELLED.to_string()),
            loading = client.is_loading() => loading,
        };
        if !loading {
            if waited {
                // Or the last "waiting" line stays while the prompt is read.
                observer.on_streaming_status("Model loaded...");
            }
            return Ok(());
        }
        if since.elapsed() >= wait.limit {
            return Err(still_loading(wait.limit));
        }
        waited = true;
        observer.on_streaming_status(&format!(
            "Waiting for the server to load its model ({} s)...",
            since.elapsed().as_secs()
        ));
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(CANCELLED.to_string()),
            _ = tokio::time::sleep(wait.poll) => {}
        }
    }
}

/// [`ApiClient::complete`], sent again when the server refused the request
/// because it is loading its model (it can stop between two requests of a
/// turn when it is started on demand). Any other failure is returned as it is.
pub(crate) async fn complete_when_loaded(
    client: &dyn ApiClient,
    observer: &dyn AcpObserver,
    cancel: &CancellationToken,
    wait: &LoadWait,
    request: ApiRequest,
) -> Result<Pin<Box<dyn Stream<Item = Result<ApiEvent>> + Send>>> {
    let mut first_refusal: Option<Instant> = None;
    loop {
        let failure = match client.complete(request.clone()).await {
            Ok(stream) => return Ok(stream),
            Err(e) => e,
        };
        if !matches!(failure.downcast_ref(), Some(ApiFailure::Loading)) {
            return Err(failure);
        }
        let since = *first_refusal.get_or_insert_with(Instant::now);
        if since.elapsed() >= wait.limit {
            return Err(anyhow!(still_loading(wait.limit)));
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(anyhow!(CANCELLED)),
            _ = tokio::time::sleep(wait.poll) => {}
        }
        wait_since(client, observer, cancel, wait, since)
            .await
            .map_err(|e| anyhow!(e))?;
    }
}

/// [`DeepseekClient::list_models`], asked again while the server is loading.
pub(crate) async fn models_when_loaded(
    client: &DeepseekClient,
    wait: &LoadWait,
) -> Result<Vec<String>> {
    let since = Instant::now();
    loop {
        let failure = match client.list_models().await {
            Ok(models) => return Ok(models),
            Err(e) => e,
        };
        if !matches!(failure.downcast_ref(), Some(ApiFailure::Loading)) {
            return Err(failure);
        }
        if since.elapsed() >= wait.limit {
            return Err(anyhow!(still_loading(wait.limit)));
        }
        tokio::time::sleep(wait.poll).await;
    }
}

/// The error of a cancelled turn, wherever the cancel is noticed.
pub(crate) const CANCELLED: &str = "turn cancelled";

fn still_loading(limit: Duration) -> String {
    let secs = limit.as_secs();
    let after = if secs >= 60 && secs.is_multiple_of(60) {
        format!("{} minutes", secs / 60)
    } else {
        format!("{limit:?}")
    };
    format!("the server is still loading its model after {after}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// Is loading for the first `loading_for` questions.
    struct Loads {
        loading_for: u32,
        asked: AtomicU32,
    }

    impl Loads {
        fn after(loading_for: u32) -> Self {
            Self {
                loading_for,
                asked: AtomicU32::new(0),
            }
        }
    }

    #[async_trait::async_trait]
    impl ApiClient for Loads {
        async fn complete(
            &self,
            _request: ApiRequest,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<ApiEvent>> + Send>>> {
            unreachable!("only the health question is asked here")
        }
        async fn is_loading(&self) -> bool {
            self.asked.fetch_add(1, Ordering::SeqCst) < self.loading_for
        }
    }

    #[derive(Default)]
    struct Statuses(Mutex<Vec<String>>);
    impl AcpObserver for Statuses {
        fn on_stream_chunk(&self, _t: &str) {}
        fn on_tool_call_started(&self, _t: &str) {}
        fn on_streaming_status(&self, t: &str) {
            self.0.lock().unwrap().push(t.to_string());
        }
        fn on_message_complete(&self, _r: &str, _c: &str) {}
        fn on_proposal_deferred(&self, _p: &Path, _o: Option<&str>, _n: &str) {}
    }

    fn wait(poll_ms: u64, limit_ms: u64) -> LoadWait {
        LoadWait {
            poll: Duration::from_millis(poll_ms),
            limit: Duration::from_millis(limit_ms),
        }
    }

    #[tokio::test]
    async fn a_loaded_server_is_asked_once_and_nothing_is_said() {
        let client = Loads::after(0);
        let observer = Statuses::default();
        let never = CancellationToken::new();
        // A poll that long would show if it slept.
        let wait = wait(60_000, 60_000);
        assert_eq!(wait_until_loaded(&client, &observer, &never, &wait).await, Ok(()));
        assert_eq!(client.asked.load(Ordering::SeqCst), 1);
        assert!(observer.0.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn it_asks_until_the_model_is_loaded() {
        let client = Loads::after(3);
        let observer = Statuses::default();
        let never = CancellationToken::new();
        let result = wait_until_loaded(&client, &observer, &never, &wait(2, 60_000)).await;
        assert_eq!(result, Ok(()));
        assert_eq!(client.asked.load(Ordering::SeqCst), 4);
        let said = observer.0.lock().unwrap();
        assert_eq!(said.len(), 4, "{said:?}");
        assert_eq!(said[0], "Waiting for the server to load its model (0 s)...");
        assert_eq!(said[3], "Model loaded...");
    }

    #[tokio::test]
    async fn it_gives_up_at_the_limit() {
        let client = Loads::after(u32::MAX);
        let never = CancellationToken::new();
        let result =
            wait_until_loaded(&client, &Statuses::default(), &never, &wait(2, 20)).await;
        assert_eq!(
            result,
            Err("the server is still loading its model after 20ms".to_string())
        );
        assert_eq!(
            still_loading(LoadWait::default().limit),
            "the server is still loading its model after 5 minutes"
        );
    }

    fn models_client(base_url: String) -> DeepseekClient {
        use super::super::config::ApiClientConfig;
        let nowhere = Path::new("/no/such/workspace");
        DeepseekClient::new(ApiClientConfig::resolve_llamacpp(nowhere, Some(base_url)))
    }

    /// A server started on demand refuses the question until it has its model.
    #[tokio::test]
    async fn the_models_of_a_loading_server_are_listed_when_it_is_ready() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        let models = || Mock::given(method("GET")).and(path("/v1/models"));
        models()
            .respond_with(ResponseTemplate::new(503).set_body_string("Loading model"))
            .up_to_n_times(2)
            .mount(&server)
            .await;
        // `models` is Ollama's form of the same list; only `data` is read.
        let list = serde_json::json!({
            "models": [{ "name": "b" }],
            "data": [{ "id": "b" }, { "id": "a", "object": "model" }, { "object": "model" }],
        });
        models()
            .respond_with(ResponseTemplate::new(200).set_body_json(list))
            .mount(&server)
            .await;

        let client = models_client(format!("{}/v1", server.uri()));
        let listed = models_when_loaded(&client, &wait(2, 60_000)).await;
        assert_eq!(listed.unwrap(), ["b", "a"]);
    }

    /// A server that switches between models says which one it has loaded.
    #[tokio::test]
    async fn the_loaded_model_is_listed_first() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};
        let server = MockServer::start().await;
        let model = |id: &str, status: &str| serde_json::json!({ "id": id, "status": { "value": status } });
        let list = serde_json::json!({ "data": [
            model("b", "unloaded"), model("c", "sleeping"), model("d", "loaded"), model("a", "unloaded"),
        ] });
        let answer = ResponseTemplate::new(200).set_body_json(list);
        Mock::given(any()).respond_with(answer).mount(&server).await;
        let client = models_client(server.uri());
        let listed = models_when_loaded(&client, &wait(2, 20)).await;
        assert_eq!(listed.unwrap(), ["d", "b", "c", "a"]);
    }

    #[tokio::test]
    async fn models_that_cannot_be_listed_say_why() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};
        let failure = async |status: u16, body: &str| {
            let server = MockServer::start().await;
            let answer = ResponseTemplate::new(status).set_body_string(body);
            Mock::given(any()).respond_with(answer).mount(&server).await;
            let client = models_client(server.uri());
            let listed = models_when_loaded(&client, &wait(2, 20)).await;
            listed.unwrap_err().to_string()
        };
        assert!(failure(404, "").await.ends_with("/models answered HTTP 404 Not Found"));
        assert!(failure(200, "<html>").await.ends_with("/models did not answer with JSON"));
        assert_eq!(
            failure(503, "").await,
            "the server is still loading its model after 20ms"
        );

        // No wait for a server that is not there.
        let client = models_client("http://127.0.0.1:9/v1".to_string());
        let started = Instant::now();
        let listed = models_when_loaded(&client, &wait(60_000, 60_000)).await;
        let failure = listed.unwrap_err().to_string();
        assert!(started.elapsed() < Duration::from_secs(30), "it waited");
        assert!(failure.starts_with("http://127.0.0.1:9/v1/models cannot be reached"), "{failure}");
    }

    /// A cancel ends the wait at once, not after the next question.
    #[tokio::test]
    async fn a_cancel_ends_the_wait() {
        let client = Loads::after(u32::MAX);
        let cancel = CancellationToken::new();
        let observer = Statuses::default();
        let limits = wait(60_000, 600_000);
        let started = Instant::now();
        let (result, ()) = tokio::join!(
            wait_until_loaded(&client, &observer, &cancel, &limits),
            async {
                tokio::time::sleep(Duration::from_millis(20)).await;
                cancel.cancel();
            }
        );
        assert_eq!(result, Err(CANCELLED.to_string()));
        assert!(started.elapsed() < Duration::from_secs(30), "it slept on");
        assert_eq!(client.asked.load(Ordering::SeqCst), 1);
    }
}
