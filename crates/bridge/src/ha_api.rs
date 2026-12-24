//! How a directive reaches HA: one trait, two transports (HTTP view or WebSocket command).

use crate::camera::BoxFut;
use crate::ha_http::{HaError, HaHttp};
use serde_json::Value;

/// Who a directive is executed for.
#[derive(Clone, Copy)]
pub struct Caller<'a> {
    /// Caller name from the config; `None` for the bridge itself (Discover, ReportState).
    pub name: Option<&'a str>,
    /// The HA token of that caller (or the bridge token).
    pub token: &'a str,
    /// HA user the directive runs as, when known directly (linked callers). `None`: the
    /// transport looks the caller up (configured callers with an own token) or uses the bridge user.
    pub user_id: Option<&'a str>,
}

/// Sends an (unwrapped) Alexa directive to HA and returns HA's Alexa event JSON.
pub trait HaApi: Send + Sync {
    fn directive<'a>(
        &'a self,
        who: Caller<'a>,
        directive: &'a Value,
    ) -> BoxFut<'a, Result<Value, HaError>>;

    /// Bridge health for the HA integration (sensors); only the WebSocket transport has it.
    fn status<'a>(&'a self, _status: &'a Value) -> BoxFut<'a, Result<(), HaError>> {
        Box::pin(async { Ok(()) })
    }

    /// A raw integration command with its own timeout (`aws_hass_bridge/camera_offer`, `camera_close`);
    /// only the WebSocket transport has it.
    fn command<'a>(
        &'a self,
        _payload: Value,
        _timeout: std::time::Duration,
    ) -> BoxFut<'a, Result<Value, HaError>> {
        Box::pin(async {
            Err(HaError::Unreachable(
                "needs ha.api = \"websocket\" and the aws_hass_bridge integration".into(),
            ))
        })
    }

    /// Forwards a newly linked Amazon account (`{"caller","name","email"}`) to the integration;
    /// only the WebSocket transport has it.
    fn account<'a>(&'a self, _account: &'a Value) -> BoxFut<'a, Result<(), HaError>> {
        Box::pin(async { Ok(()) })
    }
}

impl HaApi for HaHttp {
    fn directive<'a>(
        &'a self,
        who: Caller<'a>,
        directive: &'a Value,
    ) -> BoxFut<'a, Result<Value, HaError>> {
        Box::pin(self.post_directive(who.token, directive))
    }
}
