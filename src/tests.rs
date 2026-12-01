//! End-to-end exercise of the server half: the database, the server functions,
//! the authorisation check and the audit log, in the order a real event goes
//! through them.
//!
//! Needs a PostgreSQL database, named by `HAINVITER_TEST_DATABASE_URL` —
//! deliberately *not* the variable the application reads, because the first
//! thing this test does is drop every table in the schema.
//!
//! Everything shares one process-wide pool, so this is a single test rather than
//! several racing for it.

use crate::{
    api, audit, db, export,
    i18n::Locale,
    types::{EventInput, Rsvp, RsvpSubmission, SeatPlacement},
};

const ADMIN: &str = "test-admin-token";

#[tokio::test]
async fn an_event_can_be_created_invited_to_and_answered() {
    let Some(url) = std::env::var("HAINVITER_TEST_DATABASE_URL")
        .ok()
        .filter(|u| !u.trim().is_empty())
    else {
        // Loud rather than silent, and fatal where a database is guaranteed, so
        // a broken CI service cannot look like a pass.
        if std::env::var("HAINVITER_REQUIRE_DB").is_ok() {
            panic!("HAINVITER_TEST_DATABASE_URL must be set when HAINVITER_REQUIRE_DB is");
        }
        eprintln!(
            "\n  SKIPPED: set HAINVITER_TEST_DATABASE_URL to a scratch PostgreSQL database to \
             run the end-to-end test (its schema is dropped).\n"
        );
        return;
    };

    let dir = std::env::temp_dir().join(format!("hainviter-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");

    // SAFETY: set before anything reads the environment, and this test owns the
    // process.
    unsafe {
        std::env::set_var("HAINVITER_DATA_DIR", &dir);
        std::env::set_var("HAINVITER_ADMIN_TOKEN", ADMIN);
        std::env::set_var("HAINVITER_LOCALE", "en-US");
    }

    reset_schema(&url).await;
    db::init(&url).await.expect("database should initialise");
    {
        let client = db::client().await.expect("a connection");
        crate::auth::resolve(&**client)
            .await
            .expect("admin token should resolve");
    }
    let admin = ADMIN.to_owned();

    assert_eq!(api::locale().await.expect("locale"), Locale::EnUs);

    // ── An event ───────────────────────────────────────────────────────────
    let event_id = api::create_event(
        admin.clone(),
        EventInput {
            title: "  Dana & Yuval's Wedding  ".to_owned(),
            location: "Tel Aviv".to_owned(),
            whatsapp_message: "  Hi {name}! Join our wedding: {link}  ".to_owned(),
            starts_at: "2026-09-12T19:30".to_owned(),
            invitation_image: "  /uploads/invitation.png  ".to_owned(),
            card_message: "  Hi {name}! Celebrate {event}: {link}  ".to_owned(),
            reminder_message: "  See you at {location}! {link}  ".to_owned(),
            allow_plus_ones: true,
            ..EventInput::default()
        },
    )
    .await
    .expect("event should be created");

    let listed = api::list_events(admin.clone()).await.expect("list");
    assert_eq!(listed.len(), 1);
    // Fields are trimmed on the way in.
    assert_eq!(listed[0].title, "Dana & Yuval's Wedding");
    assert_eq!(listed[0].guest_count, 0);

    // An event with no title is refused.
    assert!(
        api::create_event(admin.clone(), EventInput::default())
            .await
            .is_err()
    );

    // ── A guest list ───────────────────────────────────────────────────────
    let added = api::add_guests(
        admin.clone(),
        event_id,
        "Dana, 2\nYuval\n\nDana\n".to_owned(),
        1,
    )
    .await
    .expect("guests should be added");
    // "Dana" appears twice in the paste and is added once.
    assert_eq!(added, 2);

    // Re-pasting the same list adds nobody — and must not error on the unique
    // index either.
    let again = api::add_guests(admin.clone(), event_id, "Dana\nYuval".to_owned(), 1)
        .await
        .expect("second paste should be accepted");
    assert_eq!(again, 0);

    // Case differences are the same name.
    let mixed_case = api::add_guests(admin.clone(), event_id, "DANA".to_owned(), 1)
        .await
        .expect("third paste should be accepted");
    assert_eq!(mixed_case, 0);

    let view = api::get_event(admin.clone(), event_id)
        .await
        .expect("event");
    assert_eq!(
        view.event.whatsapp_message,
        "Hi {name}! Join our wedding: {link}"
    );
    assert_eq!(view.event.invitation_image, "/uploads/invitation.png");
    assert_eq!(
        view.event.card_message,
        "Hi {name}! Celebrate {event}: {link}"
    );
    assert_eq!(view.event.reminder_message, "See you at {location}! {link}");
    let mut updated = view.event.clone();
    updated.invitation_image = "/uploads/new-invitation.png".to_owned();
    updated.card_message = "Join us, {name}! {link}".to_owned();
    updated.reminder_message = "One week to go! {link}".to_owned();
    updated.whatsapp_message = "Join the celebration, {name}! {link}".to_owned();
    api::update_event(admin.clone(), event_id, updated.clone())
        .await
        .expect("update event message");
    assert_eq!(
        api::get_event(admin.clone(), event_id)
            .await
            .expect("updated event")
            .event
            .whatsapp_message,
        updated.whatsapp_message
    );
    let saved = api::get_event(admin.clone(), event_id)
        .await
        .expect("saved card");
    assert_eq!(saved.event, updated);
    assert_eq!(view.guests.len(), 2);
    let dana = view
        .guests
        .iter()
        .find(|g| g.name == "Dana")
        .expect("Dana should be invited")
        .clone();
    assert_eq!(dana.max_party_size, 2);
    assert_eq!(dana.status, Rsvp::Pending);
    assert_eq!(dana.token.len(), 32);

    // ── The invitation ─────────────────────────────────────────────────────
    let invite = api::get_invite(dana.token.clone())
        .await
        .expect("invitation should resolve");
    assert_eq!(invite.guest_name, "Dana");
    assert_eq!(invite.event.title, "Dana & Yuval's Wedding");
    assert!(!invite.closed);

    assert!(
        api::get_invite("0".repeat(32)).await.is_err(),
        "an unknown token must not resolve"
    );

    // ── The reply ──────────────────────────────────────────────────────────
    let answered = api::submit_rsvp(
        dana.token.clone(),
        RsvpSubmission {
            attending: true,
            // More than her invitation covers: must be clamped, not rejected.
            party_size: 9,
            note: "  no nuts please  ".to_owned(),
            travel_city: Some(295277),
        },
    )
    .await
    .expect("reply should be recorded");
    assert_eq!(answered.status, Rsvp::Attending);
    assert_eq!(answered.party_size, 2);
    assert_eq!(answered.note, "no nuts please");
    assert_eq!(answered.travel_city, None);

    let summary = &api::list_events(admin.clone()).await.expect("list")[0];
    assert_eq!(summary.attending, 1);
    assert_eq!(summary.pending, 1);
    assert_eq!(summary.head_count, 2);

    // Declining clears the party size.
    let declined = api::submit_rsvp(
        dana.token.clone(),
        RsvpSubmission {
            attending: false,
            party_size: 2,
            note: String::new(),
            travel_city: None,
        },
    )
    .await
    .expect("a guest may change their mind");
    assert_eq!(declined.status, Rsvp::Declined);
    assert_eq!(declined.party_size, 0);

    // ── Uploaded images live in the database ───────────────────────────────
    let png: Vec<u8> = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]
        .into_iter()
        .chain(*b"not really a png body")
        .collect();
    let path = api::upload_image(admin.clone(), "cover.png".to_owned(), png.clone())
        .await
        .expect("a PNG should be accepted");
    assert!(path.starts_with("/uploads/") && path.ends_with(".png"));
    let stored_id = path.trim_start_matches("/uploads/").to_owned();
    {
        let client = db::client().await.expect("a connection");
        let (content_type, bytes) = db::load_image(&**client, &stored_id)
            .await
            .expect("load")
            .expect("the image should be there");
        assert_eq!(content_type, "image/png");
        assert_eq!(bytes, png);
    }
    // Anything that is not an image is refused on its bytes, not its name.
    assert!(
        api::upload_image(admin.clone(), "evil.png".to_owned(), b"#!/bin/sh".to_vec())
            .await
            .is_err()
    );

    // ── The seating chart ──────────────────────────────────────────────────
    let seat = |seat_index, x, y| SeatPlacement {
        guest_id: dana.id,
        seat_index,
        x,
        y,
    };
    api::save_seating(
        admin.clone(),
        event_id,
        vec![
            seat(0, 0.25, 0.5),
            seat(1, 0.30, 0.5),
            // A thousand screens away: pulled back into reach rather than
            // refused, so one bad token cannot lose the whole arrangement.
            seat(2, 1.0e9, 1.0e9),
            // Not a number at all: there is no sensible place to put this.
            seat(3, f64::NAN, 0.0),
            // Someone else's guest, which this event must not be able to seat.
            SeatPlacement {
                guest_id: dana.id + 10_000,
                seat_index: 0,
                x: 0.1,
                y: 0.1,
            },
        ],
    )
    .await
    .expect("a chart should be saved");

    let chart = api::seating_plan(admin.clone(), event_id)
        .await
        .expect("chart");
    assert_eq!(chart.len(), 3);
    assert!(chart.iter().all(|s| s.guest_id == dana.id));
    assert_eq!((chart[0].x, chart[0].y), (0.25, 0.5));
    assert!(chart[2].x.is_finite() && chart[2].x <= 4.0);

    // A chart is replaced wholesale rather than merged: what is on screen is
    // what gets stored.
    api::save_seating(admin.clone(), event_id, vec![seat(0, 0.9, 0.9)])
        .await
        .expect("a chart should be replaceable");
    let chart = api::seating_plan(admin.clone(), event_id)
        .await
        .expect("chart");
    assert_eq!(chart.len(), 1);
    assert_eq!(chart[0].x, 0.9);

    assert!(
        api::save_seating("nope".to_owned(), event_id, vec![seat(0, 0.1, 0.1)])
            .await
            .is_err(),
        "a wrong admin token must not rearrange anyone"
    );

    // ── Authorisation ──────────────────────────────────────────────────────
    for wrong in ["", "nope", &"f".repeat(32)] {
        assert!(
            api::list_events(wrong.to_owned()).await.is_err(),
            "a wrong admin token must be refused"
        );
    }
    assert!(
        api::delete_event("nope".to_owned(), event_id)
            .await
            .is_err(),
        "a wrong admin token must not delete anything"
    );
    assert_eq!(
        api::list_events(admin.clone()).await.expect("list").len(),
        1
    );

    // ── Rotating a link invalidates the old one ────────────────────────────
    let fresh = api::reissue_invite(admin.clone(), dana.id)
        .await
        .expect("a new link should be issued");
    assert_ne!(fresh, dana.token);
    assert!(api::get_invite(dana.token.clone()).await.is_err());
    assert!(api::get_invite(fresh.clone()).await.is_ok());

    // ── Importing contacts out of a shared .vcf ────────────────────────────
    // No default region is configured, so only a number already written in
    // international form is accepted — which is the safe half of that rule.
    let vcf = "BEGIN:VCARD\nVERSION:3.0\nFN:Roni Levi\nTEL;TYPE=CELL:+972 50-123-4567\nEND:VCARD\n\
               BEGIN:VCARD\nVERSION:3.0\nFN:No Number\nEND:VCARD\n";
    let imported = api::import_contacts(admin.clone(), event_id, vcf.as_bytes().to_vec(), 2)
        .await
        .expect("a .vcf should import");
    assert_eq!(imported.found, 2);
    assert_eq!(imported.added, 2);
    assert_eq!(
        imported.without_phone, 1,
        "the card with no TEL should be reported, and the guest still added"
    );

    let view = api::get_event(admin.clone(), event_id)
        .await
        .expect("event");
    let roni = view
        .guests
        .iter()
        .find(|g| g.name == "Roni Levi")
        .expect("Roni should have been imported")
        .clone();
    assert_eq!(
        roni.phone, "+972501234567",
        "an imported number should be stored in E.164"
    );

    // The same file twice must not duplicate anyone, and must not report the
    // phone backfill as a new guest.
    let again = api::import_contacts(admin.clone(), event_id, vcf.as_bytes().to_vec(), 2)
        .await
        .expect("a second import should be accepted");
    assert_eq!(again.added, 0, "re-importing must add nobody");
    assert!(
        api::import_contacts(admin.clone(), event_id, b"not a vcard".to_vec(), 1)
            .await
            .is_err(),
        "a file with no cards in it must be refused"
    );

    // ── Numbers typed by hand go through the same normalisation ────────────
    let stored = api::update_guest(
        admin.clone(),
        roni.id,
        "Roni Levi".to_owned(),
        2,
        "+972 52 999 8888".to_owned(),
    )
    .await
    .expect("a valid number should be accepted");
    assert_eq!(stored, "+972529998888");
    assert!(
        api::update_guest(
            admin.clone(),
            roni.id,
            "Roni Levi".to_owned(),
            2,
            "banana".to_owned(),
        )
        .await
        .is_err(),
        "an unparseable number must be refused rather than stored"
    );

    // ── The host's own record of who has been messaged ─────────────────────
    let sent_at = api::mark_invite_sent(admin.clone(), roni.id, true)
        .await
        .expect("marking sent should work");
    assert!(!sent_at.is_empty());
    let marked = api::get_event(admin.clone(), event_id)
        .await
        .expect("event")
        .guests
        .iter()
        .find(|g| g.id == roni.id)
        .expect("Roni")
        .invite_sent_at
        .clone();
    assert_eq!(marked, sent_at, "the marker must survive a round trip");
    assert!(
        api::mark_invite_sent(admin.clone(), roni.id, false)
            .await
            .expect("unmarking should work")
            .is_empty(),
        "clearing the marker should store nothing"
    );

    // ── The export ─────────────────────────────────────────────────────────
    let view = api::get_event(admin.clone(), event_id)
        .await
        .expect("event");
    let csv = export::responses_csv(&view.guests, "https://invites.test", "{name}: {link}");
    // Dana has no number, so her phone column is empty.
    assert!(csv.contains("Dana,,declined"));
    assert!(csv.contains(&format!("https://invites.test/i/{fresh}")));
    assert!(
        csv.contains("https://wa.me/972529998888?text="),
        "a guest with a number should get a ready wa.me link"
    );

    // ── The audit trail ────────────────────────────────────────────────────
    let log = std::fs::read_to_string(audit::log_path().expect("a configured log path"))
        .expect("audit log should exist");
    assert!(log.contains(r#""kind":"event_created""#));
    assert!(log.contains(r#""kind":"guests_added""#));
    assert!(log.contains(r#""kind":"image_uploaded""#));
    assert!(log.contains(r#""kind":"seating_saved""#));
    assert!(log.contains(r#""kind":"contacts_imported""#));
    assert!(log.contains(r#""kind":"invite_marked_sent""#));
    assert!(log.contains(r#""kind":"rsvp""#));
    assert!(log.contains("no nuts please"));
    // Both of Dana's answers are kept, not just the latest.
    assert_eq!(log.matches(r#""kind":"rsvp""#).count(), 2);

    // Deleting the event keeps the reply history.
    api::delete_event(admin.clone(), event_id)
        .await
        .expect("event should be deleted");
    assert!(
        api::list_events(admin.clone())
            .await
            .expect("list")
            .is_empty()
    );
    {
        let client = db::client().await.expect("a connection");
        let history: i64 = client
            .query_one("SELECT COUNT(*) FROM rsvp_log", &[])
            .await
            .expect("reply history should still be readable")
            .get(0);
        assert_eq!(history, 2);

        // The chart, on the other hand, is about a room that no longer exists.
        let seated: i64 = client
            .query_one("SELECT COUNT(*) FROM seats", &[])
            .await
            .expect("the seating table should still be readable")
            .get(0);
        assert_eq!(seated, 0, "deleting an event clears its seating chart");
    }

    exercise_location_planning(&admin).await;

    let _ = std::fs::remove_dir_all(&dir);
}

async fn exercise_location_planning(admin: &str) {
    const RAMAT_GAN: i32 = 293788;
    const EILAT: i32 = 295277;
    let id = api::create_event(
        admin.to_owned(),
        EventInput {
            title: "Friday dinner".to_owned(),
            plan_location: true,
            ..EventInput::default()
        },
    )
    .await
    .unwrap();
    api::add_guests(admin.to_owned(), id, "A, 4\nB\nC\nD".to_owned(), 1)
        .await
        .unwrap();
    let before = api::get_event(admin.to_owned(), id).await.unwrap();
    let plan = before.location_plan.as_ref().unwrap();
    assert_eq!(
        (plan.suggested_city, plan.provided, plan.attending),
        (None, 0, 0)
    );

    let token = |name: &str| {
        before
            .guests
            .iter()
            .find(|g| g.name == name)
            .unwrap()
            .token
            .clone()
    };
    let respond = |name: &str, attending, travel_city| {
        api::submit_rsvp(
            token(name),
            RsvpSubmission {
                attending,
                party_size: 4,
                note: String::new(),
                travel_city,
            },
        )
    };

    let invite = api::get_invite(token("A")).await.unwrap();
    assert_eq!(
        invite.event.location_label(Locale::EnUs),
        "Venue to be decided"
    );
    assert_eq!(invite.travel_city, None);
    assert!(
        invite
            .event
            .card_caption("{location}", "A", "https://invites.test", Locale::HeIl)
            .contains("המקום ייקבע בהמשך")
    );

    let guest_id = |name: &str| before.guests.iter().find(|g| g.name == name).unwrap().id;
    let set_city =
        |name: &str, city| api::set_guest_city(admin.to_owned(), id, guest_id(name), city);
    assert!(
        api::set_guest_city(token("A"), id, guest_id("A"), Some(EILAT))
            .await
            .is_err()
    );
    assert!(
        api::set_guest_city(admin.to_owned(), id + 1, guest_id("A"), Some(EILAT))
            .await
            .is_err()
    );
    assert!(set_city("A", Some(-1)).await.is_err());

    for name in ["A", "B", "C"] {
        set_city(name, Some(EILAT)).await.unwrap();
    }
    let seeded = api::get_event(admin.to_owned(), id).await.unwrap();
    let plan = seeded.location_plan.unwrap();
    assert_eq!(
        (
            plan.suggested_city,
            plan.provided,
            plan.attending,
            plan.pending_with_city
        ),
        (Some(EILAT), 3, 0, 3)
    );
    assert_eq!(
        seeded
            .guests
            .iter()
            .find(|g| g.name == "A")
            .unwrap()
            .host_city,
        Some(EILAT)
    );
    assert_eq!(
        api::get_invite(token("A")).await.unwrap().travel_city,
        Some(EILAT)
    );
    assert_eq!(api::get_invite(token("D")).await.unwrap().travel_city, None);
    assert!(
        !export::responses_csv(&seeded.guests, "https://invites.test", "{link}")
            .contains(&EILAT.to_string())
    );
    set_city("C", None).await.unwrap();

    assert_eq!(
        respond("A", true, Some(RAMAT_GAN))
            .await
            .unwrap()
            .travel_city,
        Some(RAMAT_GAN)
    );
    assert!(set_city("A", Some(EILAT)).await.is_err());
    api::reset_guest(admin.to_owned(), guest_id("A"))
        .await
        .unwrap();
    let reset = api::get_invite(token("A")).await.unwrap();
    assert_eq!(reset.status, Rsvp::Pending);
    assert_eq!(
        reset.travel_city, None,
        "reset must not expose a guest city as a host estimate"
    );
    respond("A", true, Some(RAMAT_GAN)).await.unwrap();

    set_city("D", Some(EILAT)).await.unwrap();
    assert_eq!(respond("D", true, None).await.unwrap().travel_city, None);
    assert_eq!(
        respond("D", true, Some(-1)).await.unwrap().travel_city,
        None
    );
    respond("B", true, Some(RAMAT_GAN)).await.unwrap();
    let partial = api::get_event(admin.to_owned(), id).await.unwrap();
    let plan = partial.location_plan.unwrap();
    assert_eq!(
        (plan.suggested_city, plan.provided, plan.attending),
        (None, 2, 3)
    );

    respond("C", true, Some(EILAT)).await.unwrap();
    let view = api::get_event(admin.to_owned(), id).await.unwrap();
    let plan = view.location_plan.as_ref().unwrap();
    assert_eq!(
        (plan.suggested_city, plan.provided, plan.attending),
        (Some(RAMAT_GAN), 3, 4)
    );
    assert_eq!(api::get_invite(token("D")).await.unwrap().travel_city, None);
    assert!(
        !serde_json::to_string(&view.guests)
            .unwrap()
            .contains("travel_city")
    );
    assert!(
        !export::responses_csv(&view.guests, "https://invites.test", "{link}")
            .contains("travel_city")
    );

    let declined = respond("C", false, Some(EILAT)).await.unwrap();
    assert_eq!(declined.travel_city, None);
    let plan = api::get_event(admin.to_owned(), id)
        .await
        .unwrap()
        .location_plan
        .unwrap();
    assert_eq!(
        (plan.suggested_city, plan.provided, plan.attending),
        (None, 2, 3)
    );
    respond("C", true, Some(EILAT)).await.unwrap();
    api::reset_guest(admin.to_owned(), guest_id("D"))
        .await
        .unwrap();
    set_city("D", Some(EILAT)).await.unwrap();

    api::update_event(
        admin.to_owned(),
        id,
        EventInput {
            location: "Garden Cafe".to_owned(),
            location_url: "https://example.com/map".to_owned(),
            ..view.event
        },
    )
    .await
    .unwrap();
    let confirmed = api::get_event(admin.to_owned(), id).await.unwrap();
    assert!(confirmed.location_plan.is_none());
    assert!(confirmed.guests.iter().all(|g| g.host_city.is_none()));
    assert!(set_city("A", Some(EILAT)).await.is_err());
    let after = respond("A", true, Some(RAMAT_GAN)).await.unwrap();
    assert!(!after.event.plan_location);
    assert_eq!(after.event.location_label(Locale::EnUs), "Garden Cafe");
    assert_eq!(after.event.location_url, "https://example.com/map");
    assert_eq!(after.travel_city, None);
    let client = db::client().await.unwrap();
    let retained: i64 = client
        .query_one(
            "SELECT COUNT(*) FROM guests WHERE event_id = $1 AND travel_city IS NOT NULL",
            &[&id],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(retained, 0);
    let log = std::fs::read_to_string(audit::log_path().unwrap()).unwrap();
    assert!(!log.contains("travel_city"));
}

/// What the server said has to survive the trip to a toast, and the wording the
/// transport wraps it in has changed before.
#[test]
fn a_server_error_reaches_the_user_as_the_server_wrote_it() {
    use dioxus::prelude::ServerFnError;

    let error = ServerFnError::new("that file is not an image");
    assert_eq!(crate::ui::message_of(&error), "that file is not an image");

    // A transport failure never reached our code, so its own wording is all
    // there is to show.
    let unreachable = ServerFnError::Deserialization("unexpected end of input".to_owned());
    assert_eq!(crate::ui::message_of(&unreachable), unreachable.to_string());
}

/// An upload that the endpoints accept must also fit through the transport: a
/// `Vec<u8>` argument is JSON, where a byte costs up to four characters, and the
/// framework answers a body over the limit with a panic rather than a message.
#[test]
fn the_body_limit_leaves_room_for_the_largest_upload() {
    let largest = api::MAX_IMAGE_BYTES.max(api::MAX_VCF_BYTES);
    assert!(
        api::MAX_REQUEST_BYTES >= 4 * largest + 1024,
        "MAX_REQUEST_BYTES ({}) is too small for a {largest}-byte upload",
        api::MAX_REQUEST_BYTES,
    );
}

/// Drops and recreates the schema so the test starts from nothing.
async fn reset_schema(url: &str) {
    let (client, connection) = tokio_postgres::connect(url, tokio_postgres::NoTls)
        .await
        .expect("the test database should be reachable");
    let handle = tokio::spawn(connection);
    client
        .batch_execute("DROP SCHEMA public CASCADE; CREATE SCHEMA public;")
        .await
        .expect("schema should be resettable");
    drop(client);
    let _ = handle.await;
}
