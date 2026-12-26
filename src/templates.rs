//! The template mirror: what Meta holds for the account, copied here so the
//! admin can list and preview it and a send can be checked before it is made.

use chrono::{SecondsFormat, Utc};
use laterite_core::query::{bind_values, build};
use laterite_core::sea_query;
use laterite_core::serde_json::{self, Value};
use laterite_core::sqlx;
use laterite_core::{AnyRowExt, Crypt, Db};
use sea_query::{Expr, Order, Query};

use crate::graph::{Method, Request};
use crate::schema::{WhatsappTemplateEvents as Events, WhatsappTemplates as Templates};
use crate::{Account, WhatsAppError};

/// A message template, as Meta last reported it.
#[derive(Clone, Debug, PartialEq)]
pub struct Template {
    /// The row id.
    pub id: i64,
    /// Meta's id.
    pub wa_id: String,
    /// The template's name.
    pub name: String,
    /// Its language, such as `en` or `en_US`.
    pub language: String,
    /// MARKETING, UTILITY or AUTHENTICATION.
    pub category: String,
    /// APPROVED, PENDING, REJECTED and the rest of Meta's states.
    pub status: String,
    /// Why Meta rejected it, when it said.
    pub rejected_reason: Option<String>,
    /// The components as Meta returns them.
    pub components: Value,
    /// When it was last read from Meta.
    pub synced_at: String,
    /// The module that seeded it, when one did.
    pub source: Option<String>,
    /// When it was sent to Meta for review.
    pub submitted_at: Option<String>,
    /// When Meta approved or rejected it.
    pub reviewed_at: Option<String>,
}

/// Held here because the WhatsApp credential is not set up and working yet.
pub const WAITING: &str = "WAITING";
/// Held here, ready to be sent to Meta for review.
pub const READY: &str = "READY";
/// Sent to Meta; recorded in a template's history, never as its status.
pub const SUBMITTED: &str = "SUBMITTED";
/// Meta refused to take it for review; recorded in its history.
pub const NOT_TAKEN: &str = "NOT_TAKEN";

/// One status a template passed through.
#[derive(Clone, Debug, PartialEq)]
pub struct Event {
    /// [`WAITING`], [`READY`], [`SUBMITTED`], [`NOT_TAKEN`] or a status Meta reported.
    pub status: String,
    /// Meta's reason or the refusal, when there was one.
    pub detail: Option<String>,
    /// When it happened.
    pub at: String,
}

impl Template {
    /// Whether Meta lets it be sent.
    pub fn approved(&self) -> bool {
        self.status == "APPROVED"
    }

    /// Whether it is held here and Meta has not seen it.
    pub fn held(&self) -> bool {
        self.status == WAITING || self.status == READY
    }

    /// How long Meta took to decide, once it has.
    pub fn review_took(&self) -> Option<chrono::Duration> {
        let at = |t: &Option<String>| {
            chrono::DateTime::parse_from_rfc3339(t.as_deref()?)
                .ok()
                .map(|t| t.with_timezone(&Utc))
        };
        Some(at(&self.reviewed_at)? - at(&self.submitted_at)?)
    }

    /// How long it has been in review, while it is.
    pub fn in_review_for(&self) -> Option<chrono::Duration> {
        if self.status != "PENDING" {
            return None;
        }
        let submitted = chrono::DateTime::parse_from_rfc3339(self.submitted_at.as_deref()?).ok()?;
        Some(Utc::now() - submitted.with_timezone(&Utc))
    }

    fn component(&self, kind: &str) -> Option<&Value> {
        self.components.as_array()?.iter().find(|c| {
            c.get("type")
                .and_then(Value::as_str)
                .is_some_and(|t| t.eq_ignore_ascii_case(kind))
        })
    }

    /// How many `{{n}}` parameters the body takes.
    pub fn body_params(&self) -> usize {
        let body = self
            .component("BODY")
            .and_then(|c| c.get("text"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        (1..=99)
            .take_while(|n| body.contains(&format!("{{{{{n}}}}}")))
            .count()
    }

    /// Whether its first URL button ends in a parameter.
    pub fn button_param(&self) -> bool {
        self.buttons()
            .iter()
            .any(|(kind, _, target)| kind == "URL" && target.contains("{{1}}"))
    }

    /// The buttons as `(type, text, url or phone number)`.
    fn buttons(&self) -> Vec<(String, String, String)> {
        let text = |b: &Value, key: &str| {
            b.get(key)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        self.component("BUTTONS")
            .and_then(|c| c.get("buttons"))
            .and_then(Value::as_array)
            .map(|buttons| {
                buttons
                    .iter()
                    .map(|b| {
                        let target = match text(b, "url") {
                            url if url.is_empty() => text(b, "phone_number"),
                            url => url,
                        };
                        (
                            text(b, "type").to_ascii_uppercase(),
                            text(b, "text"),
                            target,
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The body as written, with its `{{n}}` in place.
    pub fn body_text(&self) -> String {
        self.component("BODY")
            .and_then(|c| c.get("text"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    }

    /// The sample Meta holds for each value the body takes, in order.
    pub fn body_samples(&self) -> Vec<String> {
        self.component("BODY")
            .and_then(|c| c.pointer("/example/body_text/0"))
            .and_then(Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The message as it was written: every `{{n}}` left in place.
    pub fn outline(&self) -> Preview {
        self.drawn(&[], None, false)
    }

    /// The message as a recipient reads it, with `body` and `button` filled
    /// in. A parameter with no value keeps Meta's own sample, or its `{{n}}`.
    pub fn preview(&self, body: &[String], button: Option<&str>) -> Preview {
        self.drawn(body, button, true)
    }

    fn drawn(&self, body: &[String], button: Option<&str>, sampled: bool) -> Preview {
        let text_of = |kind: &str| {
            self.component(kind)
                .and_then(|c| c.get("text"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        let samples = |kind: &str, pointer: &str| -> Vec<String> {
            self.component(kind)
                .and_then(|c| c.pointer(pointer))
                .and_then(Value::as_array)
                .map(|values| {
                    values
                        .iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default()
        };
        let fill = |text: String, given: &[String], samples: &[String]| {
            let mut out = text;
            let samples: &[String] = if sampled { samples } else { &[] };
            for n in 1..=given.len().max(samples.len()) {
                if let Some(value) = given.get(n - 1).or_else(|| samples.get(n - 1)) {
                    out = out.replace(&format!("{{{{{n}}}}}"), value);
                }
            }
            out
        };
        let header = self
            .component("HEADER")
            .filter(|c| {
                c.get("format")
                    .and_then(Value::as_str)
                    .is_none_or(|f| f.eq_ignore_ascii_case("TEXT"))
            })
            .map(|_| {
                fill(
                    text_of("HEADER"),
                    &[],
                    &samples("HEADER", "/example/header_text"),
                )
            })
            .filter(|h| !h.is_empty());
        let button_samples: Vec<String> = self
            .component("BUTTONS")
            .and_then(|c| c.get("buttons"))
            .and_then(Value::as_array)
            .and_then(|buttons| {
                buttons.iter().find_map(|b| {
                    b.get("example")
                        .and_then(Value::as_array)
                        .and_then(|e| e.first())
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
            })
            .into_iter()
            .collect();
        let given_button: Vec<String> = button.map(str::to_string).into_iter().collect();
        let media = self
            .component("HEADER")
            .and_then(|c| c.get("format"))
            .and_then(Value::as_str)
            .map(str::to_ascii_uppercase)
            .filter(|format| format != "TEXT");
        Preview {
            media,
            header,
            body: fill(
                text_of("BODY"),
                body,
                &samples("BODY", "/example/body_text/0"),
            ),
            footer: Some(text_of("FOOTER")).filter(|f| !f.is_empty()),
            buttons: self
                .buttons()
                .into_iter()
                .map(|(kind, text, target)| {
                    (kind, text, fill(target, &given_button, &button_samples))
                })
                .collect(),
        }
    }
}

/// A template as a recipient reads it.
#[derive(Clone, Debug, PartialEq)]
pub struct Preview {
    /// The header's kind when it is not text: `IMAGE`, `VIDEO`, `DOCUMENT`
    /// or `LOCATION`.
    pub media: Option<String>,
    /// The header line, when the template has a text header.
    pub header: Option<String>,
    /// The body.
    pub body: String,
    /// The footer line.
    pub footer: Option<String>,
    /// The buttons as `(type, text, url or phone number)`.
    pub buttons: Vec<(String, String, String)>,
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn from_row(row: &sqlx::any::AnyRow) -> Result<Template, sqlx::Error> {
    use sqlx::Row;
    Ok(Template {
        id: row.try_get::<i64, _>("id")?,
        wa_id: row.get_text("wa_id")?,
        name: row.get_text("name")?,
        language: row.get_text("language")?,
        category: row.get_text("category")?,
        status: row.get_text("status")?,
        rejected_reason: row
            .get_text_opt("rejected_reason")?
            .filter(|r| !r.is_empty() && r != "NONE"),
        components: serde_json::from_str(&row.get_text("components")?).unwrap_or(Value::Null),
        synced_at: row.get_text("synced_at")?,
        source: row.get_text_opt("source")?.filter(|s| !s.is_empty()),
        submitted_at: row.get_text_opt("submitted_at")?.filter(|s| !s.is_empty()),
        reviewed_at: row.get_text_opt("reviewed_at")?.filter(|s| !s.is_empty()),
    })
}

const COLUMNS: [Templates; 12] = [
    Templates::Id,
    Templates::WaId,
    Templates::Name,
    Templates::Language,
    Templates::Category,
    Templates::Status,
    Templates::RejectedReason,
    Templates::Components,
    Templates::SyncedAt,
    Templates::Source,
    Templates::SubmittedAt,
    Templates::ReviewedAt,
];

/// Whether `status` is Meta's decision on a review.
fn decided(status: &str) -> bool {
    matches!(status, "APPROVED" | "REJECTED")
}

/// Adds a status to a template's history.
pub(crate) async fn record(
    db: &Db,
    name: &str,
    language: &str,
    status: &str,
    detail: Option<&str>,
    at: &str,
) -> Result<(), WhatsAppError> {
    let (sql, values) = build(
        db.backend,
        Query::insert()
            .into_table(Events::Table)
            .columns([
                Events::Name,
                Events::Language,
                Events::Status,
                Events::Detail,
                Events::At,
            ])
            .values_panic([
                name.into(),
                language.into(),
                status.into(),
                detail.filter(|d| !d.is_empty()).map(str::to_string).into(),
                at.into(),
            ])
            .to_owned(),
    );
    bind_values(sqlx::query(&sql), values)
        .execute(&db.pool)
        .await?;
    Ok(())
}

/// Every status a template passed through, oldest first.
pub async fn history(db: &Db, name: &str, language: &str) -> Result<Vec<Event>, WhatsAppError> {
    let (sql, values) = build(
        db.backend,
        Query::select()
            .columns([Events::Status, Events::Detail, Events::At])
            .from(Events::Table)
            .and_where(Expr::col(Events::Name).eq(name))
            .and_where(Expr::col(Events::Language).eq(language))
            .order_by(Events::At, Order::Asc)
            .order_by(Events::Id, Order::Asc)
            .to_owned(),
    );
    let rows = bind_values(sqlx::query(&sql), values)
        .fetch_all(&db.pool)
        .await?;
    rows.iter()
        .map(|row| {
            Ok(Event {
                status: row.get_text("status")?,
                detail: row.get_text_opt("detail")?,
                at: row.get_text("at")?,
            })
        })
        .collect::<Result<_, sqlx::Error>>()
        .map_err(Into::into)
}

/// Every mirrored template, by name then language.
pub async fn list(db: &Db) -> Result<Vec<Template>, WhatsAppError> {
    let (sql, values) = build(
        db.backend,
        Query::select()
            .columns(COLUMNS)
            .from(Templates::Table)
            .order_by(Templates::Name, Order::Asc)
            .order_by(Templates::Language, Order::Asc)
            .to_owned(),
    );
    let rows = bind_values(sqlx::query(&sql), values)
        .fetch_all(&db.pool)
        .await?;
    Ok(rows.iter().map(from_row).collect::<Result<_, _>>()?)
}

/// The mirrored template with this row id.
pub async fn find(db: &Db, id: i64) -> Result<Option<Template>, WhatsAppError> {
    let (sql, values) = build(
        db.backend,
        Query::select()
            .columns(COLUMNS)
            .from(Templates::Table)
            .and_where(Expr::col(Templates::Id).eq(id))
            .to_owned(),
    );
    let row = bind_values(sqlx::query(&sql), values)
        .fetch_optional(&db.pool)
        .await?;
    Ok(row.as_ref().map(from_row).transpose()?)
}

/// The mirrored template with this name and language.
pub async fn named(db: &Db, name: &str, language: &str) -> Result<Option<Template>, WhatsAppError> {
    let (sql, values) = build(
        db.backend,
        Query::select()
            .columns(COLUMNS)
            .from(Templates::Table)
            .and_where(Expr::col(Templates::Name).eq(name))
            .and_where(Expr::col(Templates::Language).eq(language))
            .to_owned(),
    );
    let row = bind_values(sqlx::query(&sql), values)
        .fetch_optional(&db.pool)
        .await?;
    Ok(row.as_ref().map(from_row).transpose()?)
}

/// Writes one template Meta reported: a new row, or the existing one for its
/// name and language brought up to date.
pub(crate) async fn store(db: &Db, template: &Value, at: &str) -> Result<(), WhatsAppError> {
    let text = |key: &str| {
        template
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let (name, language) = (text("name"), text("language"));
    if name.is_empty() || language.is_empty() {
        return Ok(());
    }
    let components = template
        .get("components")
        .cloned()
        .unwrap_or_else(|| Value::Array(Vec::new()))
        .to_string();
    let status = text("status").to_ascii_uppercase();
    let existing = named(db, &name, &language).await?;
    if existing.as_ref().is_none_or(|row| row.status != status) {
        let reason = text("rejected_reason");
        let reason = (reason != "NONE").then_some(reason.as_str());
        record(db, &name, &language, &status, reason, at).await?;
    }
    let (sql, values) = match existing {
        Some(row) => {
            let mut update = Query::update();
            update
                .table(Templates::Table)
                .value(Templates::WaId, text("id"))
                .value(Templates::Category, text("category").to_ascii_uppercase())
                .value(Templates::Status, status.clone())
                .value(Templates::RejectedReason, text("rejected_reason"))
                .value(Templates::Components, components)
                .value(Templates::SyncedAt, at)
                .and_where(Expr::col(Templates::Id).eq(row.id));
            if decided(&status) && row.status != status && row.reviewed_at.is_none() {
                update.value(Templates::ReviewedAt, at);
            }
            build(db.backend, update.to_owned())
        }
        None => build(
            db.backend,
            Query::insert()
                .into_table(Templates::Table)
                .columns([
                    Templates::WaId,
                    Templates::Name,
                    Templates::Language,
                    Templates::Category,
                    Templates::Status,
                    Templates::RejectedReason,
                    Templates::Components,
                    Templates::SyncedAt,
                ])
                .values_panic([
                    text("id").into(),
                    name.into(),
                    language.into(),
                    text("category").to_ascii_uppercase().into(),
                    text("status").to_ascii_uppercase().into(),
                    text("rejected_reason").into(),
                    components.into(),
                    at.into(),
                ])
                .to_owned(),
        ),
    };
    bind_values(sqlx::query(&sql), values)
        .execute(&db.pool)
        .await?;
    Ok(())
}

/// Sets the status Meta reported for a template, by name and language. Meta
/// writes the language with a hyphen here and an underscore elsewhere.
pub(crate) async fn set_status(
    db: &Db,
    name: &str,
    language: &str,
    status: &str,
    reason: Option<&str>,
) -> Result<(), WhatsAppError> {
    let status = status.to_ascii_uppercase();
    let at = now();
    let languages = [language.replace('-', "_"), language.to_string()];
    let mut rows = Vec::new();
    for language in &languages {
        if let Some(row) = named(db, name, language).await? {
            if !rows.iter().any(|r: &Template| r.id == row.id) {
                rows.push(row);
            }
        }
    }
    for row in rows {
        if row.status != status {
            record(db, &row.name, &row.language, &status, reason, &at).await?;
        }
        let (sql, values) = {
            let mut update = Query::update();
            update
                .table(Templates::Table)
                .value(Templates::Status, status.clone())
                .value(Templates::RejectedReason, reason.unwrap_or_default())
                .value(Templates::SyncedAt, at.clone())
                .and_where(Expr::col(Templates::Id).eq(row.id));
            if decided(&status) && row.status != status && row.reviewed_at.is_none() {
                update.value(Templates::ReviewedAt, at.clone());
            }
            build(db.backend, update.to_owned())
        };
        bind_values(sqlx::query(&sql), values)
            .execute(&db.pool)
            .await?;
    }
    Ok(())
}

/// Reads every template from Meta into the mirror and drops the rows Meta no
/// longer has. Returns how many it holds.
pub async fn sync(db: &Db, crypt: &Crypt) -> Result<usize, WhatsAppError> {
    let account = Account::lease(db, crypt).await?;
    let at = now();
    let mut path = format!(
        "{}/message_templates?fields=id,name,language,status,category,components,rejected_reason&limit=100",
        account.business_account_id
    );
    let mut count = 0;
    // A page at a time, as far as Meta says there is more.
    for _ in 0..50 {
        let answer = match account.call(Method::Get, &path, None).await {
            Ok(answer) => answer,
            Err(e) => {
                account.failed(&e).await;
                return Err(e.into());
            }
        };
        for template in answer
            .get("data")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            store(db, template, &at).await?;
            count += 1;
        }
        let after = answer
            .pointer("/paging/cursors/after")
            .and_then(Value::as_str);
        match (answer.pointer("/paging/next"), after) {
            (Some(next), Some(after)) if !next.is_null() => {
                path = format!(
                    "{}/message_templates?fields=id,name,language,status,category,components,rejected_reason&limit=100&after={after}",
                    account.business_account_id
                );
            }
            _ => break,
        }
    }
    let (sql, values) = build(
        db.backend,
        Query::delete()
            .from_table(Templates::Table)
            .and_where(Expr::col(Templates::SyncedAt).ne(at.as_str()))
            .and_where(Expr::col(Templates::WaId).ne(""))
            .to_owned(),
    );
    bind_values(sqlx::query(&sql), values)
        .execute(&db.pool)
        .await?;
    account.used().await;
    // Meta answered for the account, so the setup works: seeded templates a
    // switch of account dropped come back, and the held ones may go for review.
    crate::seeds::plant(db, true).await?;
    crate::seeds::promote(db).await?;
    Ok(count)
}

/// A template being written, before Meta has seen it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Draft {
    /// Lowercase letters, digits and underscores.
    pub name: String,
    /// MARKETING, UTILITY or AUTHENTICATION.
    pub category: String,
    /// The language code, such as `en` or `en_US`.
    pub language: String,
    /// A line above the body, without values.
    pub header: String,
    /// The message, with `{{1}}`, `{{2}}` where values go.
    pub body: String,
    /// A sample for each value in the body, in order.
    pub samples: Vec<String>,
    /// A line under the body.
    pub footer: String,
    /// A button's label; with no `button_url` it is a quick reply.
    pub button_text: String,
    /// Where a URL button goes.
    pub button_url: String,
    /// For an authentication template: the minutes the code lasts, shown
    /// under the message. `0` shows none.
    pub code_expiry_minutes: u32,
    /// For an authentication template: whether the message warns against
    /// sharing the code.
    pub security_note: bool,
}

impl Draft {
    /// The draft as the template it would become, to preview it.
    pub fn as_template(&self) -> Template {
        Template {
            id: 0,
            wa_id: String::new(),
            name: self.name.clone(),
            language: self.language.clone(),
            category: self.category.to_ascii_uppercase(),
            status: "DRAFT".to_string(),
            rejected_reason: None,
            components: self.components(),
            synced_at: String::new(),
            source: None,
            submitted_at: None,
            reviewed_at: None,
        }
    }

    /// Whether this is an authentication template, whose wording is Meta's.
    pub fn is_authentication(&self) -> bool {
        self.category.eq_ignore_ascii_case("AUTHENTICATION")
    }

    /// An authentication template's parts. The wording is Meta's own, kept
    /// here so the template previews and counts its values before Meta has
    /// seen it; [`for_meta`] strips it again on the way out.
    fn code_components(&self) -> Value {
        let mut body = "*{{1}}* is your verification code.".to_string();
        if self.security_note {
            body.push_str(" For your security, do not share this code.");
        }
        let mut components = vec![serde_json::json!({
            "type": "BODY",
            "text": body,
            "add_security_recommendation": self.security_note,
            "example": { "body_text": [["482913"]] },
        })];
        if self.code_expiry_minutes > 0 {
            components.push(serde_json::json!({
                "type": "FOOTER",
                "text": format!("This code expires in {} minutes.", self.code_expiry_minutes),
                "code_expiration_minutes": self.code_expiry_minutes,
            }));
        }
        let label = match self.button_text.trim() {
            "" => "Copy code",
            label => label,
        };
        components.push(serde_json::json!({ "type": "BUTTONS", "buttons": [{
            "type": "URL",
            "otp_type": "COPY_CODE",
            "text": label,
            "url": "https://www.whatsapp.com/otp/code/?otp_type=COPY_CODE&code=otp{{1}}",
        }] }));
        Value::Array(components)
    }

    pub(crate) fn components(&self) -> Value {
        if self.is_authentication() {
            return self.code_components();
        }
        let mut components = Vec::new();
        if !self.header.trim().is_empty() {
            components.push(serde_json::json!({
                "type": "HEADER", "format": "TEXT", "text": self.header.trim(),
            }));
        }
        let mut body = serde_json::json!({ "type": "BODY", "text": self.body.trim() });
        if !self.samples.is_empty() {
            body["example"] = serde_json::json!({ "body_text": [self.samples] });
        }
        components.push(body);
        if !self.footer.trim().is_empty() {
            components.push(serde_json::json!({ "type": "FOOTER", "text": self.footer.trim() }));
        }
        if !self.button_text.trim().is_empty() {
            let button = if self.button_url.trim().is_empty() {
                serde_json::json!({ "type": "QUICK_REPLY", "text": self.button_text.trim() })
            } else {
                serde_json::json!({
                    "type": "URL", "text": self.button_text.trim(), "url": self.button_url.trim(),
                })
            };
            components.push(serde_json::json!({ "type": "BUTTONS", "buttons": [button] }));
        }
        Value::Array(components)
    }

    /// What is wrong with the draft, by field; empty when Meta's stated rules
    /// are met.
    pub fn problems(&self) -> Vec<(&'static str, String)> {
        let mut problems = Vec::new();
        let mut add = |field: &'static str, what: &str| problems.push((field, what.to_string()));
        let name = self.name.trim();
        if name.is_empty()
            || name.len() > 512
            || !name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        {
            add("name", "Use lowercase letters, digits and underscores.");
        }
        if !["MARKETING", "UTILITY", "AUTHENTICATION"]
            .contains(&self.category.to_ascii_uppercase().as_str())
        {
            add("category", "Choose a category.");
        }
        if self.language.trim().is_empty() {
            add("language", "Give the language code, such as en.");
        }
        if self.is_authentication() {
            if self.code_expiry_minutes > 90 {
                add(
                    "code_expiry_minutes",
                    "A code lasts 1 to 90 minutes, or leave it out.",
                );
            }
            if self.button_text.chars().count() > 25 {
                add(
                    "code_button_text",
                    "A button's label is at most 25 characters.",
                );
            }
            return problems;
        }
        if self.header.chars().count() > 60 {
            add("header", "A header is at most 60 characters.");
        }
        if self.header.contains("{{") {
            add("header", "Write the header without values.");
        }
        let body = self.body.trim();
        if body.is_empty() || body.chars().count() > 1024 {
            add("body", "Write the message, in at most 1024 characters.");
        }
        let takes = self.as_template().body_params();
        let named = body.matches("{{").count();
        if named != takes {
            add(
                "body",
                "Number the values in order: {{1}}, {{2}}, with none skipped or repeated.",
            );
        }
        if takes != self.samples.iter().filter(|s| !s.trim().is_empty()).count()
            || takes != self.samples.len()
        {
            add(
                "samples",
                "Give one sample for each value in the message, one a line.",
            );
        }
        if self.footer.chars().count() > 60 {
            add("footer", "A footer is at most 60 characters.");
        }
        if self.button_text.chars().count() > 25 {
            add("button_text", "A button's label is at most 25 characters.");
        }
        let url = self.button_url.trim();
        if !url.is_empty()
            && (self.button_text.trim().is_empty()
                || !url.starts_with("https://")
                || url.contains("{{"))
        {
            add(
                "button_url",
                "Give the button a label and an https address without values.",
            );
        }
        problems
    }
}

/// Submits a draft to Meta for review and mirrors it as Meta answers. The
/// draft must have no [`problems`](Draft::problems).
pub async fn submit(db: &Db, crypt: &Crypt, draft: &Draft) -> Result<(), WhatsAppError> {
    if let Some((_, problem)) = draft.problems().into_iter().next() {
        return Err(WhatsAppError::Refused(problem));
    }
    send_for_review(
        db,
        crypt,
        draft.name.trim(),
        draft.language.trim(),
        &draft.category.to_ascii_uppercase(),
        draft.components(),
    )
    .await
}

/// Sends a template held here, seeded or waiting, to Meta for review.
pub async fn submit_held(db: &Db, crypt: &Crypt, id: i64) -> Result<(), WhatsAppError> {
    let template = find(db, id)
        .await?
        .ok_or_else(|| WhatsAppError::Refused("No such template.".to_string()))?;
    if template.status != READY {
        return Err(WhatsAppError::Refused(match template.status.as_str() {
            WAITING => "Set up the WhatsApp credential and test its connection first.".to_string(),
            _ => "Meta already has this template.".to_string(),
        }));
    }
    send_for_review(
        db,
        crypt,
        &template.name,
        &template.language,
        &template.category,
        template.components.clone(),
    )
    .await
}

/// Sends every template that is ready; returns how many Meta took and the
/// first refusal.
pub async fn submit_ready(
    db: &Db,
    crypt: &Crypt,
) -> Result<(usize, Option<String>), WhatsAppError> {
    let mut taken = 0;
    let mut refused = None;
    for template in list(db).await?.into_iter().filter(|t| t.status == READY) {
        match submit_held(db, crypt, template.id).await {
            Ok(()) => taken += 1,
            Err(WhatsAppError::Store(e)) => return Err(WhatsAppError::Store(e)),
            Err(e) => {
                refused.get_or_insert_with(|| format!("{}: {e}", template.name));
            }
        }
    }
    Ok((taken, refused))
}

/// The components as Meta takes them at submission. An authentication
/// template is sent without wording: its body, footer and button are named
/// by their properties alone, and Meta writes the text.
pub fn for_meta(category: &str, components: &Value) -> Value {
    if !category.eq_ignore_ascii_case("AUTHENTICATION") {
        return components.clone();
    }
    let kind = |c: &Value| {
        c.get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_ascii_uppercase()
    };
    let parts = components.as_array().cloned().unwrap_or_default();
    Value::Array(
        parts
            .iter()
            .filter_map(|c| {
                match kind(c).as_str() {
                "BODY" => Some(serde_json::json!({
                    "type": "BODY",
                    "add_security_recommendation": c
                        .get("add_security_recommendation")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                })),
                "FOOTER" => c.get("code_expiration_minutes").map(|minutes| {
                    serde_json::json!({ "type": "FOOTER", "code_expiration_minutes": minutes })
                }),
                "BUTTONS" => {
                    let label = c["buttons"][0]["text"].as_str().unwrap_or("Copy code");
                    Some(serde_json::json!({ "type": "BUTTONS", "buttons": [{
                        "type": "OTP", "otp_type": "COPY_CODE", "text": label,
                    }] }))
                }
                _ => None,
            }
            })
            .collect(),
    )
}

/// The call that puts a template in Meta's review, and its record here.
async fn send_for_review(
    db: &Db,
    crypt: &Crypt,
    name: &str,
    language: &str,
    category: &str,
    components: Value,
) -> Result<(), WhatsAppError> {
    let account = Account::lease(db, crypt).await?;
    let request = serde_json::json!({
        "name": name,
        "language": language,
        "category": category,
        "components": for_meta(category, &components),
    });
    let path = format!("{}/message_templates", account.business_account_id);
    let at = now();
    match account.call(Method::Post, &path, Some(request)).await {
        Ok(answer) => {
            let text = |key: &str, otherwise: &str| {
                answer
                    .get(key)
                    .and_then(Value::as_str)
                    .unwrap_or(otherwise)
                    .to_string()
            };
            record(db, name, language, SUBMITTED, None, &at).await?;
            let mirrored = serde_json::json!({
                "id": text("id", ""),
                "name": name,
                "language": language,
                "category": text("category", category),
                "status": text("status", "PENDING"),
                "components": components,
            });
            store(db, &mirrored, &at).await?;
            let (sql, values) = build(
                db.backend,
                Query::update()
                    .table(Templates::Table)
                    .value(Templates::SubmittedAt, at.as_str())
                    .and_where(Expr::col(Templates::Name).eq(name))
                    .and_where(Expr::col(Templates::Language).eq(language))
                    .to_owned(),
            );
            bind_values(sqlx::query(&sql), values)
                .execute(&db.pool)
                .await?;
            account.used().await;
            Ok(())
        }
        Err(e) => {
            record(db, name, language, NOT_TAKEN, Some(&e.message), &at).await?;
            account.failed(&e).await;
            Err(e.into())
        }
    }
}

/// Deletes a template at Meta, in the one language of this row, and drops it
/// from the mirror.
pub async fn delete(db: &Db, crypt: &Crypt, template: &Template) -> Result<(), WhatsAppError> {
    if template.held() {
        return drop_row(db, template.id).await;
    }
    let account = Account::lease(db, crypt).await?;
    let path = format!(
        "{}/message_templates?hsm_id={}&name={}",
        account.business_account_id, template.wa_id, template.name
    );
    if let Err(e) = account.call(Method::Delete, &path, None).await {
        account.failed(&e).await;
        return Err(e.into());
    }
    drop_row(db, template.id).await?;
    account.used().await;
    Ok(())
}

async fn drop_row(db: &Db, id: i64) -> Result<(), WhatsAppError> {
    let (sql, values) = build(
        db.backend,
        Query::delete()
            .from_table(Templates::Table)
            .and_where(Expr::col(Templates::Id).eq(id))
            .to_owned(),
    );
    bind_values(sqlx::query(&sql), values)
        .execute(&db.pool)
        .await?;
    Ok(())
}

/// Sends a request built by the account: used by [`sync`] and the screens.
impl Account {
    pub(crate) async fn call(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, crate::graph::GraphError> {
        crate::graph::graph()
            .call(Request {
                method,
                version: self.version.clone(),
                path: path.to_string(),
                token: self.token.clone(),
                body,
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_review_is_timed_from_submission_to_decision() {
        assert_eq!(
            template().review_took(),
            Some(chrono::Duration::minutes(192))
        );
        assert_eq!(
            crate::view::span(chrono::Duration::minutes(192)),
            "3 h 12 min"
        );
        assert_eq!(
            crate::view::span(chrono::Duration::minutes(3000)),
            "2 d 2 h"
        );
        assert!(
            template().in_review_for().is_none(),
            "decided, so not in review"
        );
    }

    fn template() -> Template {
        Template {
            id: 1,
            wa_id: "9".into(),
            name: "order_ready".into(),
            language: "en".into(),
            category: "UTILITY".into(),
            status: "APPROVED".into(),
            rejected_reason: None,
            components: serde_json::json!([
                { "type": "HEADER", "format": "TEXT", "text": "Order {{1}}", "example": { "header_text": ["A-100"] } },
                { "type": "BODY", "text": "Hi {{1}}, your order is ready at {{2}}.", "example": { "body_text": [["Asha", "Indiranagar"]] } },
                { "type": "FOOTER", "text": "Acme" },
                { "type": "BUTTONS", "buttons": [
                    { "type": "URL", "text": "Track", "url": "https://acme.test/o/{{1}}", "example": ["A-100"] },
                    { "type": "QUICK_REPLY", "text": "Thanks" }
                ] }
            ]),
            synced_at: String::new(),
            source: None,
            submitted_at: Some("2026-12-01T10:00:00Z".into()),
            reviewed_at: Some("2026-12-01T13:12:00Z".into()),
        }
    }

    #[test]
    fn a_draft_names_what_meta_would_refuse() {
        let good = Draft {
            name: "order_ready".into(),
            category: "utility".into(),
            language: "en".into(),
            body: "Hi {{1}}, order {{2}} is ready.".into(),
            samples: vec!["Asha".into(), "A-100".into()],
            button_text: "Track".into(),
            button_url: "https://acme.test/orders".into(),
            ..Draft::default()
        };
        assert!(good.problems().is_empty(), "{:?}", good.problems());
        assert_eq!(
            good.as_template().preview(&[], None).body,
            "Hi Asha, order A-100 is ready."
        );
        let fields = |draft: &Draft| -> Vec<&'static str> {
            draft
                .problems()
                .into_iter()
                .map(|(field, _)| field)
                .collect()
        };
        let bad = Draft {
            name: "Order Ready".into(),
            body: "Hi {{1}} and {{3}}".into(),
            samples: vec!["Asha".into()],
            button_url: "http://acme.test".into(),
            ..good.clone()
        };
        assert_eq!(fields(&bad), vec!["name", "body", "button_url"]);
        let unsampled = Draft {
            samples: vec!["Asha".into()],
            ..good
        };
        assert_eq!(fields(&unsampled), vec!["samples"]);
    }

    #[test]
    fn a_preview_fills_given_values_then_metas_samples() {
        let t = template();
        assert_eq!(t.body_params(), 2);
        assert!(t.button_param());
        let sample = t.preview(&[], None);
        assert_eq!(sample.header.as_deref(), Some("Order A-100"));
        assert_eq!(sample.body, "Hi Asha, your order is ready at Indiranagar.");
        assert_eq!(sample.footer.as_deref(), Some("Acme"));
        assert_eq!(sample.buttons[0].2, "https://acme.test/o/A-100");
        let filled = t.preview(&["Ravi".to_string()], Some("B-7"));
        assert_eq!(filled.body, "Hi Ravi, your order is ready at Indiranagar.");
        assert_eq!(filled.buttons[0].2, "https://acme.test/o/B-7");
        assert_eq!(
            filled.buttons[1],
            ("QUICK_REPLY".into(), "Thanks".into(), String::new())
        );
    }
}
