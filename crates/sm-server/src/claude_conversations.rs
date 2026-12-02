//! Compressed copies of Claude agents' conversation files (sm#2726).
//!
//! Claude Code deletes a conversation file once nothing has written to it for
//! its `cleanupPeriodDays` (30 days by default). `claude --resume` reads only
//! that local file, so an agent idle past the window could not be restored:
//! Claude printed "No conversation found" and exited. sm keeps its own zstd
//! copy of each agent's conversation, keyed by Claude's conversation id, and
//! writes it back before resuming when Claude's file is gone.

use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result};

/// Directory, beside the session registry, that holds the copies.
pub const DIR_NAME: &str = "claude-conversations";
const EXTENSION: &str = "jsonl.zst";
const LEVEL: i32 = 3;

#[derive(Debug, Clone)]
pub struct ConversationCopies {
    root: PathBuf,
}

impl ConversationCopies {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn copy_path(&self, conversation_id: &str) -> Option<PathBuf> {
        valid_id(conversation_id).then(|| self.root.join(format!("{conversation_id}.{EXTENSION}")))
    }

    /// Refresh the copy of `transcript` when the source changed after the copy
    /// was written. Returns whether a new copy was written.
    pub fn refresh(&self, conversation_id: &str, transcript: &Path) -> Result<bool> {
        let Some(copy) = self.copy_path(conversation_id) else {
            return Ok(false);
        };
        let source_modified = match fs::metadata(transcript) {
            Ok(metadata) if metadata.is_file() => metadata.modified()?,
            Ok(_) => return Ok(false),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        // A copy carries its source's mtime from when the read began, so an
        // append during compression still looks newer next time.
        if modified(&copy).is_some_and(|copied| copied >= source_modified) {
            return Ok(false);
        }
        fs::create_dir_all(&self.root)
            .with_context(|| format!("create {}", self.root.display()))?;
        let temporary = temporary_beside(&copy);
        let written = (|| -> Result<()> {
            let mut input = BufReader::new(File::open(transcript)?);
            let mut encoder = zstd::stream::write::Encoder::new(
                BufWriter::new(File::create(&temporary)?),
                LEVEL,
            )?;
            io::copy(&mut input, &mut encoder)?;
            let output = encoder.finish()?;
            let file = output.into_inner().map_err(|error| error.into_error())?;
            file.sync_all()?;
            file.set_modified(source_modified)?;
            fs::rename(&temporary, &copy)?;
            Ok(())
        })();
        if written.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        written.with_context(|| format!("copy {} to {}", transcript.display(), copy.display()))?;
        Ok(true)
    }

    /// Write the copy of `conversation_id` to `destination`. Returns false when
    /// sm holds no copy.
    pub fn put_back(&self, conversation_id: &str, destination: &Path) -> Result<bool> {
        let Some(copy) = self.copy_path(conversation_id) else {
            return Ok(false);
        };
        let file = match File::open(&copy) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
        }
        let temporary = temporary_beside(destination);
        let written = (|| -> Result<()> {
            let mut decoder = zstd::stream::read::Decoder::new(file)?;
            let mut output = BufWriter::new(File::create(&temporary)?);
            io::copy(&mut decoder, &mut output)?;
            output.flush()?;
            fs::rename(&temporary, destination)?;
            Ok(())
        })();
        if written.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        written
            .with_context(|| format!("restore {} to {}", copy.display(), destination.display()))?;
        Ok(true)
    }
}

/// Claude conversation ids are UUIDs; anything else never names a file here.
fn valid_id(conversation_id: &str) -> bool {
    !conversation_id.is_empty()
        && conversation_id.len() <= 128
        && conversation_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

fn modified(path: &Path) -> Option<SystemTime> {
    fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
}

fn temporary_beside(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".tmp-{}", std::process::id()));
    path.with_file_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(label: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "sm-claude-conversations-{label}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn copy_round_trips_and_refreshes_only_after_the_source_changes() {
        let root = temp_root("round-trip");
        let copies = ConversationCopies::new(root.join(DIR_NAME));
        let transcript = root.join("project").join("abc-123.jsonl");
        fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        fs::write(&transcript, "{\"type\":\"user\"}\n".repeat(200)).unwrap();

        assert!(copies.refresh("abc-123", &transcript).unwrap());
        assert!(!copies.refresh("abc-123", &transcript).unwrap());
        let copy = copies.copy_path("abc-123").unwrap();
        assert!(fs::metadata(&copy).unwrap().len() < fs::metadata(&transcript).unwrap().len());

        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(&transcript, "{\"type\":\"assistant\"}\n".repeat(300)).unwrap();
        assert!(copies.refresh("abc-123", &transcript).unwrap());

        let restored = root.join("elsewhere").join("abc-123.jsonl");
        assert!(copies.put_back("abc-123", &restored).unwrap());
        assert_eq!(fs::read(&restored).unwrap(), fs::read(&transcript).unwrap());
        assert!(!copies
            .put_back("never-copied", &root.join("x.jsonl"))
            .unwrap());
        assert!(!copies
            .refresh("abc-123", &root.join("missing.jsonl"))
            .unwrap());
        assert!(copies.copy_path("../escape").is_none());
        fs::remove_dir_all(root).unwrap();
    }
}
