//! Pages anyone can open: sign up, confirm and unsubscribe.

use super::pages::{list_boxes, picked, Fields};
use super::*;
use crate::mail::Mail;
use crate::ui::{bare, brand, error_text, field, PageResult};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Form;
use maud::{html, Markup};

/// A second email to the same person has to wait this long.
const ASK_AGAIN_MINUTES: u64 = 10;
const MOST_SIGNUPS_PER_HOUR: u32 = 200;

fn card(app: &App, title: &str, body: Markup) -> Markup {
    bare(app, title, None, html! { div class="center" { div class="card" { (brand(app)) br; h1 { (title) } br; (body) } } })
}

fn open_lists(app: &App) -> Result<Vec<List>> {
    let lists: Vec<List> = app.db.read(|r| r.list(LISTS))?;
    Ok(lists.into_iter().filter(|l| l.open).collect())
}

fn join_form(app: &App, lists: &[List], form: &Fields, error: &str) -> Markup {
    let value = |name: &str| form.get(name).map_or("", String::as_str);
    // With only one list there is nothing to choose.
    let chosen = if lists.len() == 1 { vec![lists[0].id] } else { picked(form) };
    card(app, "Newsletter", html! {
        @if lists.is_empty() { p class="muted" { "Sign-up is closed at the moment." } } @else { form method="post" {
            @if lists.len() == 1 && !lists[0].about.is_empty() { p { (lists[0].about) } br; }
            (field("Email", "email", value("email")).email().autocomplete("email"))
            (field("Name", "name", value("name")).autocomplete("name").optional())
            @if lists.len() > 1 { (list_boxes(lists, &chosen)) } @else { input type="hidden" name={ "list-" (lists[0].id) } value="on"; }
            // People don't see this one. Programs that fill in everything do.
            div class="unseen" aria-hidden="true" { input name="website" tabindex="-1" autocomplete="off"; }
            (error_text(error))
            button class="btn primary" { "Sign up" }
            br; br;
            p class="muted small" { "You'll get an email to confirm. You can unsubscribe at any time." }
        } }
    })
}

async fn join_page(State(app): State<App>) -> PageResult {
    Ok(join_form(&app, &open_lists(&app)?, &Fields::new(), ""))
}

/// Saves the wish and returns who to ask by email, if anyone.
fn sign_up(app: &App, form: &Fields, open: &[List]) -> Result<Option<Person>> {
    let value = |name: &str| form.get(name).map_or("", String::as_str);
    let address = clean_email(value("email"))?;
    let name = text(value("name"), "Name", 100)?;
    let wanted: Vec<u64> = picked(form).into_iter().filter(|id| open.iter().any(|l| l.id == *id)).collect();
    if wanted.is_empty() {
        return Err(AppError::invalid("Choose at least one newsletter"));
    }
    let now = now_ms();
    if !value("website").is_empty() || !allows_signup(app, now) {
        return Ok(None);
    }
    app.db.write(|w| {
        let mut person = match person_by(w, EMAILS, &address)? {
            Some(person) => person,
            None => new_person(w, address, name, Status::Waiting)?,
        };
        let has_all = person.status == Status::Active && wanted.iter().all(|l| person.lists.contains(l));
        if has_all || now.saturating_sub(person.asked) < ASK_AGAIN_MINUTES * 60_000 {
            return Ok(None);
        }
        (person.wanted, person.asked) = (wanted, now);
        w.put(PEOPLE, person.id, &person)?;
        Ok(Some(person))
    })
}

fn allows_signup(app: &App, now: u64) -> bool {
    let mut signups = app.apps.news.signups.lock().unwrap_or_else(|e| e.into_inner());
    let hour = now / 3_600_000;
    if signups.0 != hour {
        *signups = (hour, 0);
    }
    signups.1 += 1;
    signups.1 <= MOST_SIGNUPS_PER_HOUR
}

async fn ask_to_confirm(app: App, person: Person) {
    let Ok(mailer) = send::mailer(&app) else { return };
    let client = &app.config.client.name;
    let link = format!("{}/news/confirm/{}", app.config.server.site, person.token);
    let content = html! {
        h1 { "Please confirm" }
        p { "Someone, hopefully you, asked for the newsletter of " (client) "." }
        p { a class="button" href=(link) { "Yes, sign me up" } }
    };
    let footer = html! { p { "If this wasn't you, ignore this email. You won't get another one." } };
    // Without the name: anyone could have typed it, and it would reach a stranger.
    let sent = mailer.send(Mail {
        to: &person.email, name: "", subject: "Please confirm your email address",
        text: format!("Someone, hopefully you, asked for the newsletter of {client}.\n\nTo confirm, open:\n{link}\n\nIf this wasn't you, ignore this email.\n"),
        html: letter::frame(&app.config, content, footer), leave: None,
    }).await;
    if let Err(e) = sent {
        eprintln!("a confirmation email was not sent: {}", e.text());
    }
}

/// The answer never tells whether an address is already known.
async fn join_send(State(app): State<App>, Form(form): Form<Fields>) -> PageResult<Response> {
    let open = open_lists(&app)?;
    if !open.is_empty() && send::mailer(&app).is_err() {
        let answer = join_form(&app, &open, &form, "Sign-up doesn't work at the moment. Please try again later.");
        return Ok((StatusCode::SERVICE_UNAVAILABLE, answer).into_response());
    }
    match sign_up(&app, &form, &open) {
        Err(e) => return Ok((e.status, join_form(&app, &open, &form, &e.message)).into_response()),
        // Sent in the background, so the answer takes equally long for everyone.
        Ok(Some(person)) => { tokio::spawn(ask_to_confirm(app.clone(), person)); }
        Ok(None) => {}
    }
    Ok(card(&app, "Check your inbox", html! {
        p { "If this address isn't subscribed yet, an email is on its way. Open the link in it to confirm." }
        br; p class="muted small" { "Nothing there after a few minutes? Look in the spam folder." }
    }).into_response())
}

fn by_token(app: &App, token: &str) -> Result<Person> {
    app.db.read(|r| {
        let id = r.0.open_table(TOKENS)?.get(token)?.map(|v| v.value());
        require(id.map_or(Ok(None), |id| r.get(PEOPLE, id))?, "This link is no longer valid. Page")
    })
}

/// A button, because mail programs open links on their own to check them.
async fn confirm_page(State(app): State<App>, Path(token): Path<String>) -> PageResult {
    let person = by_token(&app, &token)?;
    Ok(card(&app, "Confirm", html! {
        @if person.wanted.is_empty() { p { "There is nothing to confirm. You're all set." } } @else {
            p { "Send the newsletter to " b { (person.email) } "?" } br;
            form method="post" { button class="btn primary" { "Yes, sign me up" } }
        }
    }))
}

async fn confirm_send(State(app): State<App>, Path(token): Path<String>) -> PageResult {
    let id = by_token(&app, &token)?.id;
    app.db.write(|w| {
        let mut person: Person = require(w.get(PEOPLE, id)?, "Page")?;
        let wanted = known_lists(w, &std::mem::take(&mut person.wanted))?;
        if !wanted.is_empty() {
            person.status = Status::Active;
            person.agreed = format!("Signed up on the website and confirmed by email on {}", Date::today(&app.config));
            join_lists(&mut person.lists, &wanted);
            w.put(PEOPLE, id, &person)?;
        }
        Ok(())
    })?;
    Ok(card(&app, "Welcome", html! { p { "You're subscribed. The next newsletter will come to your inbox." } }))
}

async fn leave_page(State(app): State<App>, Path(token): Path<String>) -> PageResult {
    if token == "test" {
        return Ok(card(&app, "Unsubscribe", html! { p { "This is the link from a test email. In a real one, people can unsubscribe here." } }));
    }
    let person = by_token(&app, &token)?;
    Ok(card(&app, "Unsubscribe", html! {
        @if person.status == Status::Left { p { "You're already unsubscribed." } } @else {
            p { "Stop all newsletters to " b { (person.email) } "?" } br;
            form method="post" { button class="btn primary" { "Unsubscribe" } }
        }
    }))
}

/// Mail programs also send this by themselves, when someone uses their unsubscribe button.
async fn leave_send(State(app): State<App>, Path(token): Path<String>) -> PageResult {
    let id = by_token(&app, &token)?.id;
    app.db.write(|w| {
        let mut person: Person = require(w.get(PEOPLE, id)?, "Page")?;
        leave(&mut person);
        w.put(PEOPLE, id, &person)
    })?;
    Ok(card(&app, "Unsubscribed", html! {
        p { "You won't get any more newsletters." } br;
        p class="muted small" { "Changed your mind? " a href="/news/join" { "Sign up again" } }
    }))
}

pub fn routes() -> Router<App> {
    Router::new()
        .route("/news/join", get(join_page).post(join_send))
        .route("/news/confirm/{token}", get(confirm_page).post(confirm_send))
        .route("/news/leave/{token}", get(leave_page).post(leave_send))
}
