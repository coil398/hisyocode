use super::*;
use crate::root::tests::session;
use gpui::{Modifiers, MouseButton, TestAppContext, VisualTestContext, point};
use hisyocode_core::agent::{AgentEvent, FakeRule, FakeScript};
use hisyocode_core::session::PermissionMode;

mod companion;
mod split;

use split::{click, draw, question_request, remote_fixture, remote_fixture_at, remote_rpc_fixture};
