//! Firebase HTTP adapters used by the approved credential executor and the Google Cloud module.
pub mod google;
pub mod hosting;
mod google_broker;
mod publish;
pub use google_broker::{protected_site,redeem_firebase};
#[cfg(feature="test-support")]
pub mod testing {
    pub use crate::google_broker::{protected_site_at,redeem_at};
    pub use crate::publish::digest;
}
use serde_json::Value;
pub fn field<'a>(v: &'a Value, k: &str) -> google::Result<&'a str> {
    v[k].as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| google::Error::Message(format!("Missing or invalid {k}.")))
}
