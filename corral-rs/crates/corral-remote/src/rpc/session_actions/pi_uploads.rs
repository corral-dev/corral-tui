//! Pi must see the paths and body in one verified paste. Older clients send
//! individual uploads followed by a submit, without a shared message ID.
use super::*;
use crate::protocol::ChannelId;

#[derive(Hash, PartialEq, Eq)]
struct Sender {
    device: Option<[u8; 32]>,
    channel: Option<ChannelId>,
    session: String,
}

struct Batch {
    pane: String,
    updated: Instant,
    paths: Vec<String>,
}

const LIFETIME: Duration = Duration::from_secs(60);

#[derive(Default)]
struct Pending(HashMap<Sender, Batch>);

fn pending() -> std::sync::MutexGuard<'static, Pending> {
    static UPLOADS: OnceLock<Mutex<Pending>> = OnceLock::new();
    UPLOADS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn sender(ctx: Option<&RpcContext>, session: &str) -> Sender {
    Sender {
        device: ctx.and_then(|c| c.device_pubkey),
        channel: ctx.map(|c| c.channel_id),
        session: session.to_owned(),
    }
}

pub(super) fn stage(
    ctx: Option<&RpcContext>,
    session: &str,
    pane: &str,
    path: String,
) -> Result<(), &'static str> {
    pending().stage(sender(ctx, session), pane, path)
}

pub(super) fn take(
    ctx: Option<&RpcContext>,
    session: &str,
    pane: &str,
    body: &str,
) -> Result<Option<String>, &'static str> {
    pending().take(sender(ctx, session), pane, body)
}

impl Pending {
    fn stage(&mut self, key: Sender, pane: &str, path: String) -> Result<(), &'static str> {
        self.0.retain(|_, b| b.updated.elapsed() < LIFETIME);
        if self.0.len() >= 256 && !self.0.contains_key(&key) {
            return Err("Too many pending attachment uploads.");
        }
        let batch = self.0.entry(key).or_insert_with(|| Batch {
            pane: pane.to_owned(),
            updated: Instant::now(),
            paths: Vec::new(),
        });
        if batch.pane != pane || batch.paths.len() >= 64 {
            return Err("Attachment batch changed or is too large. Reattach the files.");
        }
        batch.paths.push(path);
        batch.updated = Instant::now();
        Ok(())
    }

    fn take(
        &mut self,
        key: Sender,
        pane: &str,
        body: &str,
    ) -> Result<Option<String>, &'static str> {
        let Some(batch) = self.0.remove(&key) else {
            return Ok(None);
        };
        if batch.updated.elapsed() >= LIFETIME || batch.pane != pane {
            return Err("Attachment upload expired or session changed. Reattach the files.");
        }
        let mut text = batch.paths.join(" ");
        if !body.is_empty() {
            text.push(' ');
            text.push_str(body);
        }
        Ok(Some(text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(channel: u8) -> Sender {
        Sender {
            channel: Some([channel; 16]),
            ..sender(None, "pi:test")
        }
    }

    #[test]
    fn ordered_isolated_single_use_including_image_only() {
        let mut p = Pending::default();
        p.stage(key(1), "%1", "a.jpg".into()).unwrap();
        p.stage(key(2), "%1", "b.jpg".into()).unwrap();
        p.stage(key(1), "%1", "c.txt".into()).unwrap();
        assert_eq!(
            p.take(key(1), "%1", "修复").unwrap().unwrap(),
            "a.jpg c.txt 修复"
        );
        assert_eq!(p.take(key(1), "%1", "next").unwrap(), None);
        assert_eq!(p.take(key(2), "%1", "").unwrap().unwrap(), "b.jpg");
    }

    #[test]
    fn changed_pane_or_expired_batch_cannot_be_sent() {
        let mut p = Pending::default();
        p.stage(key(1), "%1", "a.jpg".into()).unwrap();
        assert!(p.take(key(1), "%2", "body").is_err());
        p.stage(key(1), "%1", "a.jpg".into()).unwrap();
        p.0.get_mut(&key(1)).unwrap().updated -= LIFETIME;
        assert!(p.take(key(1), "%1", "body").is_err());
    }
}
