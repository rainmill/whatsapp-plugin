//! Templates a plugin brings with it. A plugin that depends on this one
//! registers each template it sends as a [`Seed`]; at boot the seeds become
//! rows held here, `WAITING` while the WhatsApp credential is not set up and
//! working, `READY` once it is. An administrator then sends them to Meta for
//! review from the Templates screen, and each is tracked from there like any
//! other.
//!
//! ```ignore
//! registry.add(rainmill_whatsapp::Seed::new("acme.shop", Draft {
//!     name: "order_ready".into(),
//!     category: "UTILITY".into(),
//!     language: "en".into(),
//!     body: "Hi {{1}}, order {{2}} is ready.".into(),
//!     samples: vec!["Asha".into(), "A-100".into()],
//!     ..Default::default()
//! }));
//! ```

use std::sync::OnceLock;

use chrono::{SecondsFormat, Utc};
use laterite_core::query::{bind_values, build};
use laterite_core::sea_query::{Expr, Query};
use laterite_core::{sqlx, Db, Registry};

use crate::schema::WhatsappTemplates as Templates;
use crate::templates::{self, Draft, READY, WAITING};
use crate::WhatsAppError;

/// A template a plugin brings with it, to be sent to Meta for review once the
/// WhatsApp credential works.
#[derive(Clone, Debug, PartialEq)]
pub struct Seed {
    /// The module that brings it, such as `acme.shop`.
    pub module: &'static str,
    /// The template.
    pub draft: Draft,
}

impl Seed {
    /// A seed from `module`.
    pub fn new(module: &'static str, draft: Draft) -> Self {
        Self { module, draft }
    }
}

static SEEDS: OnceLock<Vec<Seed>> = OnceLock::new();

/// Takes every module's seeds, once, at boot. A seed with a problem is left
/// out and logged.
pub(crate) fn gather(registry: &Registry) {
    let seeds = registry
        .items::<Seed>()
        .into_iter()
        .filter(|seed| match seed.draft.problems().first() {
            None => true,
            Some((field, problem)) => {
                tracing::error!(
                    module = seed.module,
                    template = %seed.draft.name,
                    field,
                    problem,
                    "a seeded WhatsApp template is left out"
                );
                false
            }
        })
        .cloned()
        .collect();
    let _ = SEEDS.set(seeds);
}

/// Whether Meta has answered for the account before: any template it holds.
pub(crate) async fn setup_works(db: &Db) -> Result<bool, WhatsAppError> {
    Ok(templates::list(db)
        .await?
        .iter()
        .any(|t| !t.wa_id.is_empty()))
}

/// Holds each seed that has no row for its name and language: `READY` when
/// `ready`, else `WAITING`. Returns how many it added.
pub(crate) async fn plant(db: &Db, ready: bool) -> Result<usize, WhatsAppError> {
    let status = if ready { READY } else { WAITING };
    let at = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
    let mut added = 0;
    for seed in SEEDS.get().into_iter().flatten() {
        let (name, language) = (seed.draft.name.trim(), seed.draft.language.trim());
        if templates::named(db, name, language).await?.is_some() {
            continue;
        }
        let (sql, values) = build(
            db.backend,
            Query::insert()
                .into_table(Templates::Table)
                .columns([
                    Templates::WaId,
                    Templates::Name,
                    Templates::Language,
                    Templates::Category,
                    Templates::Status,
                    Templates::Components,
                    Templates::SyncedAt,
                    Templates::Source,
                ])
                .values_panic([
                    "".into(),
                    name.into(),
                    language.into(),
                    seed.draft.category.to_ascii_uppercase().into(),
                    status.into(),
                    seed.draft.components().to_string().into(),
                    at.as_str().into(),
                    seed.module.into(),
                ])
                .to_owned(),
        );
        bind_values(sqlx::query(&sql), values)
            .execute(&db.pool)
            .await?;
        templates::record(db, name, language, status, Some(seed.module), &at).await?;
        added += 1;
    }
    Ok(added)
}

/// Marks every waiting template ready: the credential works.
pub(crate) async fn promote(db: &Db) -> Result<(), WhatsAppError> {
    let at = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
    for template in templates::list(db)
        .await?
        .into_iter()
        .filter(|t| t.status == WAITING)
    {
        let (sql, values) = build(
            db.backend,
            Query::update()
                .table(Templates::Table)
                .value(Templates::Status, READY)
                .and_where(Expr::col(Templates::Id).eq(template.id))
                .to_owned(),
        );
        bind_values(sqlx::query(&sql), values)
            .execute(&db.pool)
            .await?;
        templates::record(db, &template.name, &template.language, READY, None, &at).await?;
    }
    Ok(())
}
