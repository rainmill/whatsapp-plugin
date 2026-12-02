//! Track a template from the moment it is seeded: who seeded it, when it went
//! to Meta, when Meta decided, and every status in between.

use laterite_core::strata::*;

use crate::schema::{WhatsappTemplateEvents as Events, WhatsappTemplates as Templates};

pub struct Migration;

#[async_trait(?Send)]
impl laterite_core::Migration for Migration {
    fn name(&self) -> &str {
        "0002_track_templates"
    }

    async fn up(&self, s: &mut Schema<'_>) -> CoreResult<()> {
        for column in [
            key_col(Templates::Source),
            ColumnDef::new(Templates::SubmittedAt).text().to_owned(),
            ColumnDef::new(Templates::ReviewedAt).text().to_owned(),
        ] {
            s.exec(
                Table::alter()
                    .table(Templates::Table)
                    .add_column(column)
                    .to_owned(),
            )
            .await?;
        }
        s.exec(
            Table::create()
                .table(Events::Table)
                .if_not_exists()
                .col(
                    ColumnDef::new(Events::Id)
                        .big_integer()
                        .not_null()
                        .auto_increment()
                        .primary_key(),
                )
                .col(key_col(Events::Name).not_null())
                .col(key_col(Events::Language).not_null())
                .col(key_col(Events::Status).not_null())
                .col(ColumnDef::new(Events::Detail).text())
                .col(ColumnDef::new(Events::At).text().not_null())
                .to_owned(),
        )
        .await?;
        s.exec(
            Index::create()
                .name("whatsapp_template_events_name_language_idx")
                .table(Events::Table)
                .col(Events::Name)
                .col(Events::Language)
                .to_owned(),
        )
        .await
    }

    async fn down(&self, s: &mut Schema<'_>) -> CoreResult<()> {
        s.exec(Table::drop().table(Events::Table).to_owned()).await?;
        for column in [Templates::ReviewedAt, Templates::SubmittedAt, Templates::Source] {
            s.exec(
                Table::alter()
                    .table(Templates::Table)
                    .drop_column(column)
                    .to_owned(),
            )
            .await?;
        }
        Ok(())
    }
}
