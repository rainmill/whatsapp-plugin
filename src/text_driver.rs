//! WhatsApp as a text message driver, offered to the extension point
//! `rainmill.semaphore.driver`. Nothing here is built against the plugin
//! that owns the point: with it installed, its templates and phone codes
//! can go out as WhatsApp template messages; without it, this is never
//! called.

use laterite_core::events::{EventCx, EventError, Listener};
use laterite_core::extension::{Extension, ExtensionCx, ExtensionError, ExtensionReg, Signal};
use laterite_core::serde_json::{json, Value};
use laterite_core::strata::async_trait;
use laterite_core::{t, Registry};
use std::sync::Arc;

use crate::{templates, Message, MessageDelivered, MessageFailed, WhatsAppError};

/// The point this driver is offered to.
const POINT: &str = "rainmill.semaphore.driver";

/// The driver's code at the point.
pub const DRIVER: &str = "rainmill.whatsapp";

struct Driver;

fn unavailable(why: impl ToString) -> ExtensionError {
    ExtensionError::Unavailable(why.to_string())
}

#[async_trait]
impl Extension for Driver {
    async fn call(
        &self,
        cx: &ExtensionCx<'_>,
        action: &str,
        input: Value,
    ) -> Result<Value, ExtensionError> {
        if action != "send" {
            return Err(ExtensionError::Unsupported);
        }
        let text = |name: &str| input[name].as_str().unwrap_or_default().to_string();
        let (to, name, language) = (text("to"), text("reference"), text("language"));
        if name.is_empty() {
            return Err(unavailable(
                "no WhatsApp template is registered for this message",
            ));
        }
        let Some(queue) = cx.queue else {
            return Err(unavailable("the queue is not available"));
        };
        let known = templates::named(cx.db, &name, &language)
            .await
            .map_err(unavailable)?
            .ok_or_else(|| {
                unavailable(format!(
                    "WhatsApp has no template `{name}` in `{language}`; sync the templates"
                ))
            })?;
        let values: Vec<String> = input["values"]
            .as_array()
            .map(|all| {
                all.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        // The WhatsApp template decides how many values it takes: a code's
        // template takes the code alone.
        let mut message = Message::template(name, language).to(to);
        for value in values.iter().take(known.body_params()) {
            message = message.param(value.clone());
        }
        if known.button_param() {
            // A copy-code button carries the code itself.
            let first = values
                .first()
                .ok_or_else(|| unavailable("the WhatsApp template's button needs a value"))?;
            message = message.button(first.clone());
        }
        match crate::send(queue, cx.db, message).await {
            Ok(id) => Ok(json!({ "provider_id": id.to_string() })),
            // The number is the one thing a refusal can be about that is the
            // recipient's; everything else is the template or the account.
            Err(WhatsAppError::Refused(why)) if why.contains("phone number") => {
                Err(ExtensionError::refused("recipient", why))
            }
            Err(other) => Err(unavailable(other)),
        }
    }
}

/// Tells the point's owner a message reached the phone.
struct Delivered;

#[async_trait]
impl Listener<MessageDelivered> for Delivered {
    async fn handle(&self, cx: &EventCx<'_>, event: &MessageDelivered) -> Result<(), EventError> {
        cx.events()
            .emit(&Signal::new(
                POINT,
                DRIVER,
                "delivered",
                json!({ "provider_id": event.id.to_string() }),
            ))
            .await;
        Ok(())
    }
}

/// Tells the point's owner a message was given up on.
struct GaveUp;

#[async_trait]
impl Listener<MessageFailed> for GaveUp {
    async fn handle(&self, cx: &EventCx<'_>, event: &MessageFailed) -> Result<(), EventError> {
        cx.events()
            .emit(&Signal::new(
                POINT,
                DRIVER,
                "failed",
                json!({ "provider_id": event.id.to_string(), "reason": event.reason }),
            ))
            .await;
        Ok(())
    }
}

pub(crate) fn register(registry: &mut Registry) {
    registry.add(
        ExtensionReg::new(POINT, DRIVER, t!("WhatsApp"), Arc::new(Driver))
            .about(json!({ "needs_registration": true, "reports_delivery": true })),
    );
    registry.listen::<MessageFailed>(GaveUp);
    registry.listen::<MessageDelivered>(Delivered);
}
