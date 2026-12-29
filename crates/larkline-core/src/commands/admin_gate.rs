use std::sync::Arc;

use crate::chat::{CoreRuntime, message_sender_id};
use larkline_kernel::domain::message::InboundMessage;

pub(super) async fn can_admin(bridge: &Arc<CoreRuntime>, message: &InboundMessage) -> bool {
    bridge
        .can_run_admin_command(message_sender_id(message))
        .await
}
