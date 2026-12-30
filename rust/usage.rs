use crate::{bridge::Wire, models};
use serde_json::{Value, json};
use std::{fs, io::Write, os::unix::fs::DirBuilderExt, path::PathBuf, time::SystemTime};

pub struct Usage {
    path: PathBuf,
    model: String,
    input: Option<u64>,
    output: Option<u64>,
}

impl Usage {
    pub fn new(path: PathBuf, model: String) -> Self {
        Self {
            path,
            model,
            input: None,
            output: None,
        }
    }
    pub fn observe(&mut self, wire: Wire, event: &Value) {
        if wire == Wire::Responses && event["type"] == "response.created" {
            self.input = None;
            self.output = None;
        }
        let Some(u) = event
            .pointer("/response/usage")
            .or_else(|| event.pointer("/message/usage"))
            .or_else(|| event.get("usage"))
        else {
            return;
        };
        if let Some(n) = u["input_tokens"]
            .as_u64()
            .or_else(|| u["prompt_tokens"].as_u64())
        {
            let cached = if wire == Wire::Messages {
                u["cache_creation_input_tokens"]
                    .as_u64()
                    .unwrap_or(0)
                    .saturating_add(u["cache_read_input_tokens"].as_u64().unwrap_or(0))
            } else {
                0
            };
            self.input = Some(n.saturating_add(cached));
        }
        if let Some(n) = u["output_tokens"]
            .as_u64()
            .or_else(|| u["completion_tokens"].as_u64())
        {
            self.output = Some(n);
        }
    }

    pub async fn save(&mut self) {
        if let Some(task) = self.start_save()
            && task.await.is_err()
        {
            tracing::warn!("Context usage worker stopped");
        }
    }

    fn start_save(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        let input = self.input.take()?;
        let model = self.model.chars().take(200).collect::<String>();
        let limit = models::resolve(&model).map_or(128000, |m| m.input);
        let percent = (input as f64 / limit as f64 * 100.).min(100.);
        let level = if percent >= 95. {
            "CRITICAL"
        } else if percent >= 90. {
            "WARNING"
        } else if percent >= 80. {
            "CAUTION"
        } else {
            "NORMAL"
        };
        let data = json!({
            "schema_version":1,"model":model,"actual_limit":limit,"display_limit":limit,
            "prompt_tokens":input,"completion_tokens":self.output.unwrap_or_default(),
            "utilization_percent":(percent*100.).round()/100.,"remaining_tokens":limit.saturating_sub(input),
            "alert_level":level,"timestamp":SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_secs_f64()
        });
        let path = self.path.clone();
        let write = move || -> std::io::Result<()> {
            let dir = path.parent().unwrap_or(std::path::Path::new("."));
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
            if dir.is_symlink() {
                return Err(std::io::Error::other("symlinked state directory"));
            }
            let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
            writeln!(tmp, "{data}")?;
            tmp.as_file().sync_all()?;
            tmp.persist(path)?;
            Ok(())
        };
        Some(tokio::task::spawn_blocking(move || {
            if write().is_err() {
                tracing::warn!("Could not save context usage");
            }
        }))
    }
}

impl Drop for Usage {
    fn drop(&mut self) {
        // A disconnected client can drop the stream before its final await.
        if tokio::runtime::Handle::try_current().is_ok() {
            drop(self.start_save());
        }
    }
}
