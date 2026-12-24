/// Progress sink. The messages follow Docker's wording because API clients
/// (Wings, Compose, Portainer) parse or display them verbatim.
pub trait Progress: Send + Sync {
    /// `id` is a short layer id or empty for a global status line.
    fn update(&self, id: &str, status: &str, current: u64, total: u64);
    fn status(&self, msg: &str) {
        self.update("", msg, 0, 0);
    }
}

pub struct NoProgress;
impl Progress for NoProgress {
    fn update(&self, _: &str, _: &str, _: u64, _: u64) {}
}
