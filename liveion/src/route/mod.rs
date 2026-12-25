use std::sync::Arc;

use crate::config::Config;
use crate::stream::manager::Manager;

pub mod admin;
pub mod info;
pub mod recorder;
pub mod sdp;
pub mod session;
pub mod stream;
pub mod whep;
pub mod whip;

#[cfg(feature = "source")]
pub mod source;

#[cfg(feature = "target")]
pub mod target;

#[derive(Clone)]
pub struct AppState {
    pub config: Config,
    pub stream_manager: Arc<Manager>,
}
