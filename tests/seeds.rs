//! A plugin's templates from seed to decision: held while the credential is
//! not set up, ready once it works, sent for review, and timed until Meta
//! decides, with every status kept in the history.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use laterite_core::serde_json::{json, Value};
use laterite_core::strata::async_trait;
use laterite_core::testing::connect_test;
use laterite_core::{BootCx, Crypt, Db, Module, Registry};
use rainmill_vault::{store, ItemInput};
use rainmill_whatsapp::graph::{Graph, GraphError, Method, Request};
use rainmill_whatsapp::templates::{self, READY, SUBMITTED, WAITING};
use rainmill_whatsapp::{Draft, Seed, WhatsAppModule, KIND, SLOT};

/// Meta with no templates at first, which takes whatever is submitted.
#[derive(Default)]
struct FakeMeta {
    submitted: Mutex<Vec<Value>>,
}

#[async_trait]
impl Graph for FakeMeta {
    async fn call(&self, request: Request) -> Result<Value, GraphError> {
        if request.path.contains("message_templates") && request.method == Method::Post {
            self.submitted
                .lock()
                .unwrap()
                .push(request.body.clone().unwrap_or_default());
            return Ok(json!({ "id": "21", "status": "PENDING", "category": "UTILITY" }));
        }
        if request.path.contains("message_templates") {
            return Ok(json!({ "data": [] }));
        }
        Ok(json!({}))
    }
}

fn order_ready() -> Draft {
    Draft {
        name: "order_ready".into(),
        category: "UTILITY".into(),
        language: "en".into(),
        body: "Hi {{1}}, order {{2}} is ready.".into(),
        samples: vec!["Asha".into(), "A-100".into()],
        footer: "Reply STOP to leave".into(),
        ..Default::default()
    }
}

async fn boot(db: &Db) {
    let mut registry = Registry::new();
    registry.set_owner(WhatsAppModule.id());
    laterite_admin::manifest::register(&WhatsAppModule, &mut registry);
    registry.add(Seed::new("acme.shop", order_ready()));
    // A seed Meta would refuse is left out rather than held.
    registry.add(Seed::new(
        "acme.shop",
        Draft {
            name: "Bad Name".into(),
            ..order_ready()
        },
    ));
    WhatsAppModule
        .boot(&BootCx {
            db,
            registry: &registry,
        })
        .await
        .unwrap();
}

async fn attach(db: &Db, crypt: &Crypt) {
    let id = store::create(
        db,
        crypt,
        KIND,
        &ItemInput {
            label: "Acme WhatsApp".to_string(),
            fields: BTreeMap::from([
                ("access_token".to_string(), "token-one".to_string()),
                ("phone_number_id".to_string(), "555".to_string()),
                ("business_account_id".to_string(), "777".to_string()),
            ]),
            period_day: 1,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    store::bind(db, SLOT, id, false).await.unwrap();
}

async fn order(db: &Db) -> templates::Template {
    templates::named(db, "order_ready", "en")
        .await
        .unwrap()
        .expect("held")
}

// One test, in order: the stand-in for Meta is shared by the whole process.
#[tokio::test]
async fn seeded_templates_wait_go_for_review_and_are_timed() {
    let (db, _guard) = connect_test(&[
        rainmill_vault::migrations::migrations(),
        rainmill_whatsapp::migrations::migrations(),
    ])
    .await;
    let crypt = Crypt::ephemeral();
    let meta = Arc::new(FakeMeta::default());
    rainmill_whatsapp::use_graph(meta.clone());

    // No credential yet: the seed is held, waiting for the setup.
    boot(&db).await;
    let held = order(&db).await;
    assert_eq!(held.status, WAITING);
    assert_eq!(held.source.as_deref(), Some("acme.shop"));
    assert!(held.held() && held.wa_id.is_empty());
    assert!(templates::named(&db, "Bad Name", "en")
        .await
        .unwrap()
        .is_none());
    assert!(templates::submit_held(&db, &crypt, held.id).await.is_err());

    // Booting again adds nothing twice.
    boot(&db).await;
    assert_eq!(templates::list(&db).await.unwrap().len(), 1);

    // The credential works: a sync keeps the held row and makes it ready.
    attach(&db, &crypt).await;
    templates::sync(&db, &crypt).await.unwrap();
    assert_eq!(order(&db).await.status, READY);

    // Submitted: Meta has it in review, with the time it went.
    let (taken, refused) = templates::submit_ready(&db, &crypt).await.unwrap();
    assert_eq!((taken, refused), (1, None));
    let sent = meta.submitted.lock().unwrap()[0].clone();
    assert_eq!(sent["name"], "order_ready");
    assert_eq!(sent["components"][0]["example"]["body_text"][0][1], "A-100");
    let reviewing = order(&db).await;
    assert_eq!(reviewing.status, "PENDING");
    assert_eq!(reviewing.wa_id, "21");
    assert!(reviewing.submitted_at.is_some() && reviewing.reviewed_at.is_none());
    assert!(reviewing.in_review_for().is_some());

    // Approved through the webhook: the review is timed.
    let review = json!({ "entry": [{ "changes": [{ "field": "message_template_status_update", "value": {
        "event": "APPROVED", "message_template_name": "order_ready", "message_template_language": "en"
    } }] }] });
    rainmill_whatsapp::webhook::apply(&db, &review)
        .await
        .unwrap();
    let approved = order(&db).await;
    assert!(approved.approved());
    assert!(approved.review_took().unwrap() >= chrono::Duration::zero());

    let history: Vec<String> = templates::history(&db, "order_ready", "en")
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.status)
        .collect();
    assert_eq!(history, [WAITING, READY, SUBMITTED, "PENDING", "APPROVED"]);
}
