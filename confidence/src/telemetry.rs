use std::collections::VecDeque;
use std::sync::Mutex;

use serde::Serialize;

use crate::get_sdk_version;
use crate::models::APIConfig;

// 0.75 x the 1MB proxy limit in front of the backend.
pub const DEFAULT_MAX_BUFFER_BYTES: usize = 768 * 1024;

#[derive(Serialize, Clone, Copy, Debug, PartialEq)]
pub enum RequestStatus {
    #[serde(rename = "STATUS_SUCCESS")]
    Success,
    #[serde(rename = "STATUS_ERROR")]
    Error,
    #[serde(rename = "STATUS_TIMEOUT")]
    Timeout,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
struct RequestTrace {
    millisecond_duration: u64,
    status: RequestStatus,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
struct Trace {
    id: &'static str,
    request_trace: RequestTrace,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LibraryTraces {
    library: &'static str,
    library_version: String,
    traces: Vec<Trace>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Monitoring {
    library_traces: Vec<LibraryTraces>,
    platform: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UploadRequest<'a> {
    client_secret: &'a str,
    monitoring: Monitoring,
}

#[derive(Default)]
struct Buffer {
    traces: VecDeque<(Trace, usize)>,
    bytes: usize,
    config: Option<APIConfig>,
}

/// Buffers resolve traces and uploads them fire-and-forget, at most once.
pub struct Telemetry {
    disabled: bool,
    max_bytes: usize,
    buffer: Mutex<Buffer>,
}

impl Default for Telemetry {
    fn default() -> Self {
        Self::new(false, DEFAULT_MAX_BUFFER_BYTES)
    }
}

impl Telemetry {
    pub fn new(disabled: bool, max_bytes: usize) -> Self {
        Self { disabled, max_bytes, buffer: Mutex::new(Buffer::default()) }
    }

    pub fn record(&self, config: &APIConfig, duration_ms: u64, status: RequestStatus) {
        if self.disabled {
            return;
        }
        let trace = Trace {
            id: "TRACE_ID_RESOLVE_LATENCY",
            request_trace: RequestTrace { millisecond_duration: duration_ms, status },
        };
        let size = serde_json::to_vec(&trace).map(|v| v.len()).unwrap_or(0);
        let Ok(mut buf) = self.buffer.lock() else { return };
        buf.config = Some(config.clone());
        if buf.bytes + size >= self.max_bytes && !buf.traces.is_empty() {
            if !Self::flush_locked(&mut buf) {
                // No runtime to upload on: drop oldest until the new trace fits.
                while buf.bytes + size >= self.max_bytes {
                    match buf.traces.pop_front() {
                        Some((_, s)) => buf.bytes -= s,
                        None => break,
                    }
                }
            }
        }
        buf.bytes += size;
        buf.traces.push_back((trace, size));
    }

    pub fn flush(&self) {
        if let Ok(mut buf) = self.buffer.lock() {
            Self::flush_locked(&mut buf);
        }
    }

    /// Returns false if no upload could be started (buffer kept).
    fn flush_locked(buf: &mut Buffer) -> bool {
        if buf.traces.is_empty() {
            return true;
        }
        let (Some(config), Ok(handle)) = (buf.config.clone(), tokio::runtime::Handle::try_current()) else {
            return false;
        };
        let traces = buf.traces.drain(..).map(|(t, _)| t).collect();
        buf.bytes = 0;
        let body = UploadRequest {
            client_secret: &config.api_key,
            monitoring: Monitoring {
                library_traces: vec![LibraryTraces {
                    library: "LIBRARY_CONFIDENCE",
                    library_version: get_sdk_version(),
                    traces,
                }],
                platform: "PLATFORM_RUST",
            },
        };
        let Ok(body) = serde_json::to_string(&body) else { return true };
        let url = upload_url(&config);
        handle.spawn(async move {
            let _ = reqwest::Client::new()
                .post(url)
                .header("Content-Type", "application/json")
                .body(body)
                .send()
                .await;
        });
        true
    }

    #[cfg(test)]
    fn buffered(&self) -> (usize, usize) {
        let buf = self.buffer.lock().unwrap();
        (buf.traces.len(), buf.bytes)
    }
}

impl Drop for Telemetry {
    fn drop(&mut self) {
        self.flush();
    }
}

pub fn upload_url(config: &APIConfig) -> String {
    format!("{}/v1/telemetry:upload", config.resolver_base_url())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Region;

    fn config() -> APIConfig {
        APIConfig { api_key: "secret".into(), region: Region::EU, resolve_base_url: Some("http://127.0.0.1:1".into()) }
    }

    fn trace_size() -> usize {
        let t = Telemetry::new(false, usize::MAX);
        t.record(&config(), 5, RequestStatus::Success);
        t.buffered().1
    }

    #[test]
    fn disabled_skips_collection() {
        let t = Telemetry::new(true, DEFAULT_MAX_BUFFER_BYTES);
        t.record(&config(), 5, RequestStatus::Success);
        assert_eq!(t.buffered().0, 0);
    }

    #[test]
    fn trace_size_is_json_bytes() {
        let expected = r#"{"id":"TRACE_ID_RESOLVE_LATENCY","requestTrace":{"millisecondDuration":5,"status":"STATUS_SUCCESS"}}"#;
        assert_eq!(trace_size(), expected.len());
    }

    #[test]
    fn flushes_before_trace_that_crosses_cap() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let _guard = rt.enter();
        let size = trace_size();
        let t = Telemetry::new(false, size * 3);
        for _ in 0..3 {
            t.record(&config(), 5, RequestStatus::Success);
        }
        // Third trace would hit the cap, so the first two were flushed before it.
        assert_eq!(t.buffered(), (1, size));
    }

    #[test]
    fn drops_oldest_without_runtime() {
        let size = trace_size();
        let t = Telemetry::new(false, size * 3);
        for _ in 0..5 {
            t.record(&config(), 5, RequestStatus::Success);
        }
        assert_eq!(t.buffered(), (2, size * 2));
    }

    #[test]
    fn upload_url_uses_resolver_base() {
        assert_eq!(upload_url(&config()), "http://127.0.0.1:1/v1/telemetry:upload");
    }
}
