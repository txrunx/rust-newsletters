//! Pages for writing newsletters and looking after subscribers.

use super::send::{self, Draft, Letter, Progress, Stage};
use super::*;
use crate::clock::time;
use crate::export::{csv_file, Cell::{Plain, Text}};
use crate::input::search_box;
use crate::ui::{badge, checkbox, confirm, error_text, field, heading, stat, textarea, Page, PageResult, Visitor};
use axum::extract::Query;
use axum::http::header;
use axum::response::{IntoResponse, Redirect, Response};
use axum::Form;
use maud::{html, Markup};
use std::collections::HashMap;

pub const MENU: [(&str, &str, Role); 2] = [("/news", "Newsletters", Role::Editor), ("/news/people", "Subscribers", Role::Editor)];

/// More rows than this make a page slow and nobody reads them.
const MOST_ROWS: usize = 200;

/// A form as typed. Which lists are ticked comes as "list-3=on".
pub type Fields = HashMap<String, String>;

pub fn picked(form: &Fields) -> Vec<u64> {
    form.keys().filter_map(|k| k.strip_prefix("list-")?.parse().ok()).collect()
}

fn value<'a>(form: &'a Fields, name: &str) -> &'a str {
    form.get(name).map_or("", String::as_str)
}

pub fn list_boxes(lists: &[List], chosen: &[u64]) -> Markup {
    html! { fieldset { legend { "Lists" }
        @for list in lists { label class="check" {
            input type="checkbox" name={ "list-" (list.id) } checked[chosen.contains(&list.id)];
            span { (list.name) @if !list.about.is_empty() { span class="muted small" { (list.about) } } }
        } }
    } }
}

fn letters_page(title: &str) -> Page<'_> {
    Page { title, current: "/news", refresh_secs: None }
}

fn people_page(title: &str) -> Page<'_> {
    Page { title, current: "/news/people", refresh_secs: None }
}

fn load_lists(app: &App) -> Result<Vec<List>> {
    app.db.read(|r| r.list(LISTS))
}

fn names(lists: &[List], ids: &[u64]) -> String {
    let names: Vec<&str> = lists.iter().filter(|l| ids.contains(&l.id)).map(|l| l.name.as_str()).collect();
    names.join(", ")
}

fn people_count(n: usize) -> String {
    if n == 1 { "1 person".into() } else { format!("{n} people") }
}

// Newsletters

fn stage(letter: &Letter) -> Markup {
    match letter.stage {
        Stage::Draft => badge("", "✎", "Draft"),
        Stage::Sending => badge("retry", "→", "Sending"),
        Stage::Stopped => badge("down", "!", "Stopped"),
        Stage::Sent => badge("up", "✓", "Sent"),
    }
}

fn setup_notice(app: &App) -> Markup {
    let missing = send::missing_settings(app);
    html! { @if !missing.is_empty() { div class="card" {
        h2 { "Before you can send" }
        p { "You can already write and collect subscribers. To send, set this in " b { "client.toml" } " and start the program again:" }
        ul { @for setting in missing { li { (setting) } } }
    } } }
}

async fn letters(State(app): State<App>, Visitor(user): Visitor) -> PageResult {
    user.need(Role::Editor)?;
    let (letters, people) = app.db.read(|r| Ok((send::load_letters(r)?, r.list::<Person>(PEOPLE)?)))?;
    let active = people.iter().filter(|p| p.status == Status::Active).count();
    let add = html! { a class="btn primary" href="/news/new" { "New newsletter" } };
    Ok(letters_page("Newsletters").show(&app, &user, html! {
        (heading("Newsletters", "Write once, send to everyone who asked for it", add))
        (setup_notice(&app))
        div class="stats" {
            (stat("Active subscribers", &active.to_string()))
            (stat("Newsletters sent", &letters.iter().filter(|(l, _)| l.stage == Stage::Sent).count().to_string()))
        }
        @if letters.is_empty() {
            div class="card empty" { h2 { "No newsletters yet" } p class="muted" { "Add subscribers first, or start writing." } }
        } @else { div class="card scroll" { table {
            thead { tr { th { "Subject" } th { "Status" } th { "Date" } th class="num" { "Sent" } th class="num" { "Refused" } } }
            tbody { @for (letter, progress) in &letters { tr {
                td { a href={ "/news/" (letter.id) } { (letter.draft.subject) } }
                td { (stage(letter)) }
                td { (Date::at(&app.config, letter.started.unwrap_or(letter.created))) }
                td class="num" { (progress.sent) }
                td class="num" { (progress.failed) }
            } } }
        } } }
    }))
}

fn letter_form(app: &App, user: &User, form: &Fields, id: Option<u64>, error: &str) -> PageResult {
    let lists = load_lists(app)?;
    let title = if id.is_some() { "Edit newsletter" } else { "New newsletter" };
    let back = id.map_or_else(|| "/news".into(), |id| format!("/news/{id}"));
    Ok(letters_page(title).show(app, user, html! {
        (heading(title, "", html! {}))
        form method="post" class="card" {
            (field("Subject", "subject", value(form, "subject")))
            label { "Text"
                span class="muted small" { "Start a line with # for a heading or - for a list. **bold**, [link text](https://…), ![picture](https://…). Write {name|friend} for the person's name." }
                textarea class="letter-text" name="body" { (value(form, "body")) }
            }
            @if lists.is_empty() {
                p { "There are no lists yet. " a href="/news/lists/new" { "Make one" } " to choose who gets this." } br;
            } @else { (list_boxes(&lists, &picked(form))) }
            (error_text(error))
            div class="row" { button class="btn primary" { "Save and preview" } a class="btn" href=(back) { "Cancel" } }
        }
    }))
}

fn draft(form: &Fields) -> Draft {
    Draft { subject: value(form, "subject").into(), body: value(form, "body").into(), lists: picked(form) }
}

async fn new_letter(State(app): State<App>, Visitor(user): Visitor) -> PageResult {
    user.need(Role::Editor)?;
    let lists = load_lists(&app)?;
    // With one list there is nothing to choose.
    let form = lists.iter().filter(|_| lists.len() == 1).map(|l| (format!("list-{}", l.id), "on".into())).collect();
    letter_form(&app, &user, &form, None, "")
}

/// Goes to the newsletter, or shows the form again with what was typed.
fn after_saving(app: &App, user: &User, form: &Fields, id: Option<u64>, saved: Result<Letter>) -> PageResult<Response> {
    Ok(match saved {
        Ok(letter) => Redirect::to(&format!("/news/{}", letter.id)).into_response(),
        Err(e) => (e.status, letter_form(app, user, form, id, &e.message)?).into_response(),
    })
}

async fn new_letter_send(State(app): State<App>, Visitor(user): Visitor, Form(form): Form<Fields>) -> PageResult<Response> {
    user.need(Role::Editor)?;
    after_saving(&app, &user, &form, None, send::create(&app, &user, draft(&form)))
}

async fn edit_letter(State(app): State<App>, Visitor(user): Visitor, Path(id): Path<u64>) -> PageResult {
    user.need(Role::Editor)?;
    let draft = app.db.read(|r| send::load_letter(r, id))?.draft;
    let mut form: Fields = draft.lists.iter().map(|l| (format!("list-{l}"), "on".into())).collect();
    form.extend([("subject".into(), draft.subject), ("body".into(), draft.body)]);
    letter_form(&app, &user, &form, Some(id), "")
}

async fn edit_letter_send(State(app): State<App>, Visitor(user): Visitor, Path(id): Path<u64>, Form(form): Form<Fields>) -> PageResult<Response> {
    user.need(Role::Editor)?;
    after_saving(&app, &user, &form, Some(id), send::update(&app, &user, id, draft(&form)))
}

fn actions(letter: &Letter) -> Markup {
    let here = format!("/news/{}", letter.id);
    html! { div class="row" {
        @match letter.stage {
            Stage::Draft => {
                a class="btn" href={ (here) "/edit" } { "Edit" }
                form method="post" action={ (here) "/test" } { button class="btn" { "Send me a test" } }
                a class="btn primary" href={ (here) "/send" } { "Send…" }
            }
            Stage::Sending => form method="post" action={ (here) "/stop" } { button class="btn" { "Stop sending" } },
            Stage::Stopped => form method="post" action={ (here) "/send" } { button class="btn primary" { "Go on sending" } },
            Stage::Sent => {}
        }
        @if letter.stage != Stage::Draft { form method="post" action={ (here) "/copy" } { button class="btn" { "Copy as draft" } } }
        @if letter.stage != Stage::Sending { a class="btn danger" href={ (here) "/delete" } { "Delete" } }
    } }
}

fn progress_cards(progress: &Progress) -> Markup {
    html! { div class="stats" {
        (stat("Sent", &progress.sent.to_string()))
        (stat("Still waiting", &progress.waiting.to_string()))
        (stat("Address refused", &progress.failed.to_string()))
        @if progress.unclear > 0 { (stat("Unclear", &progress.unclear.to_string())) }
    } }
}

fn show_letter(app: &App, user: &User, id: u64, notice: &str, error: &str) -> PageResult<Response> {
    user.need(Role::Editor)?;
    let (letter, progress, failures, lists, people) = app.db.read(|r| {
        Ok((send::load_letter(r, id)?, send::progress(r, id)?, send::failures(r, id)?, r.list::<List>(LISTS)?, r.list::<Person>(PEOPLE)?))
    })?;
    let is_draft = letter.stage == Stage::Draft;
    let is_sending = letter.stage == Stage::Sending;
    let to = names(&lists, &letter.draft.lists);
    let page = Page { title: &letter.draft.subject, current: "/news", refresh_secs: is_sending.then_some(5) };
    let body = page.show(app, user, html! {
        (heading(&letter.draft.subject, "", actions(&letter)))
        @if !notice.is_empty() { p class="notice" role="status" { (notice) } }
        (error_text(error))
        @if is_draft { (setup_notice(app)) } @else { (progress_cards(&progress)) }
        @if let Some(problem) = &letter.problem { div class="card" {
            h2 { "Sending stopped by itself" }
            p { (problem) }
            p class="muted small" { "Fix this, then go on. Nobody gets the newsletter twice." }
        } }
        div class="card" { dl class="facts" {
            dt { "Status" } dd { (stage(&letter)) }
            dt { "To" } dd { @if to.is_empty() { "No list chosen" } @else { (to) }
                @if is_draft { ", " (people_count(send::audience(&people, &letter.draft.lists))) } }
            @if let Some(started) = letter.started { dt { "Sending began" } dd { (time(&app.config, started)) } }
        } }
        @if progress.unclear > 0 && !is_sending { p class="muted small" { "Unclear means the program was stopped at that moment. Those people are not tried again, so nobody gets it twice." } br; }
        @if !failures.is_empty() { div class="card scroll" {
            h2 { "Refused addresses" }
            table {
                thead { tr { th { "Email" } th { "Answer from the mail server" } } }
                tbody { @for (person, email, reason) in failures.iter().take(MOST_ROWS) { tr {
                    td { a href={ "/news/people/" (person) } { (email) } }
                    td class="wide" { (reason) }
                } } }
            }
        } }
        iframe class="letter" src={ "/news/" (id) "/preview" } title="Preview of the email" sandbox="" {}
    });
    // This page may show the preview inside it.
    let policy = "default-src 'none'; img-src 'self'; style-src 'self'; form-action 'self'; frame-src 'self'; base-uri 'none'; frame-ancestors 'none'";
    Ok(([(header::CONTENT_SECURITY_POLICY, policy)], body).into_response())
}

async fn letter_page(State(app): State<App>, Visitor(user): Visitor, Path(id): Path<u64>) -> PageResult<Response> {
    show_letter(&app, &user, id, "", "")
}

async fn preview(State(app): State<App>, Visitor(user): Visitor, Path(id): Path<u64>) -> PageResult<Response> {
    user.need(Role::Editor)?;
    let letter = app.db.read(|r| send::load_letter(r, id))?;
    let headers = [
        (header::CONTENT_TYPE, "text/html; charset=utf-8"),
        (header::CONTENT_SECURITY_POLICY, "default-src 'none'; style-src 'unsafe-inline'; img-src https: http:; frame-ancestors 'self'; sandbox"),
        (header::X_FRAME_OPTIONS, "SAMEORIGIN"),
        (header::REFERRER_POLICY, "no-referrer"),
    ];
    Ok((headers, letter::html(&app.config, &letter.draft.body, &user.name, "#")).into_response())
}

async fn test_send(State(app): State<App>, Visitor(user): Visitor, Path(id): Path<u64>) -> PageResult<Response> {
    match send::send_test(&app, &user, id).await {
        Ok(()) => show_letter(&app, &user, id, &format!("A test is on its way to {}", user.email), ""),
        Err(e) => show_letter(&app, &user, id, "", &e.message),
    }
}

async fn send_page(State(app): State<App>, Visitor(user): Visitor, Path(id): Path<u64>) -> PageResult {
    user.need(Role::Editor)?;
    let (letter, people) = app.db.read(|r| Ok((send::load_letter(r, id)?, r.list::<Person>(PEOPLE)?)))?;
    let readers = send::audience(&people, &letter.draft.lists);
    let minutes = readers.div_ceil(app.config.news.per_minute as usize);
    let text = format!("It can't be changed or taken back after that. Sending takes about {minutes} min.");
    Ok(letters_page("Send newsletter").show(&app, &user, confirm(&format!("Send \"{}\" to {}?", letter.draft.subject, people_count(readers)), &text, "Send now", &format!("/news/{id}"))))
}

async fn send_send(State(app): State<App>, Visitor(user): Visitor, Path(id): Path<u64>) -> PageResult<Response> {
    match send::start(&app, &user, id) {
        Ok(_) => Ok(Redirect::to(&format!("/news/{id}")).into_response()),
        Err(e) => show_letter(&app, &user, id, "", &e.message),
    }
}

async fn stop_send(State(app): State<App>, Visitor(user): Visitor, Path(id): Path<u64>) -> PageResult<Response> {
    match send::stop(&app, &user, id) {
        Ok(_) => Ok(Redirect::to(&format!("/news/{id}")).into_response()),
        Err(e) => show_letter(&app, &user, id, "", &e.message),
    }
}

async fn copy_send(State(app): State<App>, Visitor(user): Visitor, Path(id): Path<u64>) -> PageResult<Redirect> {
    user.need(Role::Editor)?;
    let draft = app.db.read(|r| send::load_letter(r, id))?.draft;
    let copy = send::create(&app, &user, draft)?;
    Ok(Redirect::to(&format!("/news/{}/edit", copy.id)))
}

async fn delete_letter(State(app): State<App>, Visitor(user): Visitor, Path(id): Path<u64>) -> PageResult {
    user.need(Role::Editor)?;
    let subject = app.db.read(|r| send::load_letter(r, id))?.draft.subject;
    let text = "The text and the record of who got it are deleted. This can't be undone.";
    Ok(letters_page("Delete newsletter").show(&app, &user, confirm(&format!("Delete {subject}?"), text, "Delete", &format!("/news/{id}"))))
}

async fn delete_letter_send(State(app): State<App>, Visitor(user): Visitor, Path(id): Path<u64>) -> PageResult<Redirect> {
    send::remove(&app, &user, id)?;
    Ok(Redirect::to("/news"))
}

// Subscribers and lists

fn person_status(status: Status) -> Markup {
    match status {
        Status::Waiting => badge("retry", "…", "Not confirmed"),
        Status::Active => badge("up", "✓", "Active"),
        Status::Left => badge("", "■", "Unsubscribed"),
    }
}

#[derive(Deserialize)]
struct Search {
    #[serde(default)]
    q: String,
}

async fn people(State(app): State<App>, Visitor(user): Visitor, Query(search): Query<Search>) -> PageResult {
    user.need(Role::Editor)?;
    let (people, lists) = app.db.read(|r| Ok((load_people(r)?, r.list::<List>(LISTS)?)))?;
    let words = search.q.trim().to_lowercase();
    let found: Vec<&Person> = people.iter().filter(|p| p.email.contains(&words) || p.name.to_lowercase().contains(&words)).collect();
    let actions = html! { div class="row" {
        a class="btn" href="/news/lists/new" { "New list" }
        @if !lists.is_empty() { a class="btn primary" href="/news/people/add" { "Add people" } }
    } };
    Ok(people_page("Subscribers").show(&app, &user, html! {
        (heading("Subscribers", "Only people who agreed to get email", actions))
        @if lists.is_empty() {
            div class="card empty" { h2 { "Make a list first" } p class="muted" { "For example \"News\" or \"Regular customers\". People can be on more than one." } }
        } @else {
            div class="card scroll" { table {
                thead { tr { th { "List" } th { "Sign-up page" } th class="num" { "Active" } } }
                tbody { @for list in &lists { tr {
                    td { a href={ "/news/lists/" (list.id) } { (list.name) } }
                    td { @if list.open { a href="/news/join" { "Open" } } @else { "Closed" } }
                    td class="num" { (send::audience(&people, &[list.id])) }
                } } }
            } }
            (search_box("Email or name", &search.q))
            @if found.is_empty() { div class="card empty" { p class="muted" { "Nobody found" } } } @else {
                div class="card scroll" { table {
                    thead { tr { th { "Email" } th { "Name" } th { "Status" } th { "Lists" } } }
                    tbody { @for person in found.iter().take(MOST_ROWS) { tr {
                        td { a href={ "/news/people/" (person.id) } { (person.email) } }
                        td { (person.name) }
                        td { (person_status(person.status)) }
                        td { (names(&lists, &person.lists)) }
                    } } }
                } }
                @if found.len() > MOST_ROWS { p class="muted small" { "These are the first " (MOST_ROWS) " of " (found.len()) ". Search to find others." } br; }
                a class="btn" href="/news/people/export.csv" { "Download as spreadsheet (CSV)" }
            }
        }
    }))
}

async fn export(State(app): State<App>, Visitor(user): Visitor) -> PageResult<Response> {
    user.need(Role::Editor)?;
    let (people, lists) = app.db.read(|r| Ok((load_people(r)?, r.list::<List>(LISTS)?)))?;
    let rows: Vec<(Person, String)> = people.into_iter().map(|p| { let on = names(&lists, &p.lists); (p, on) }).collect();
    Ok(csv_file("subscribers.csv", "Email,Name,Status,Lists,How they agreed", rows.iter().map(|(p, on)| {
        let status = match p.status { Status::Waiting => "not confirmed", Status::Active => "active", Status::Left => "unsubscribed" };
        vec![Text(&p.email), Text(&p.name), Plain(status.into()), Text(on), Text(&p.agreed)]
    })))
}

fn add_form(app: &App, user: &User, form: &Fields, error: &str) -> PageResult {
    Ok(people_page("Add people").show(app, user, html! {
        (heading("Add people", "", html! {}))
        form method="post" class="card narrow" {
            (textarea("People", "people", value(form, "people"), "One per line: email, or email and name with a comma between. You can paste from a spreadsheet."))
            (list_boxes(&load_lists(app)?, &picked(form)))
            (field("How did they agree?", "agreed", value(form, "agreed")).hint("Kept as proof, like \"Paper form at the counter\". Sending to people who didn't agree is against the law in many countries."))
            (error_text(error))
            div class="row" { button class="btn primary" { "Add" } a class="btn" href="/news/people" { "Cancel" } }
        }
    }))
}

async fn add_page(State(app): State<App>, Visitor(user): Visitor) -> PageResult {
    user.need(Role::Editor)?;
    add_form(&app, &user, &Fields::new(), "")
}

async fn add_send(State(app): State<App>, Visitor(user): Visitor, Form(form): Form<Fields>) -> PageResult<Response> {
    let new = NewPeople { people: value(&form, "people").into(), lists: picked(&form), agreed: value(&form, "agreed").into() };
    let done = match import(&app, &user, &new) {
        Ok(done) => done,
        Err(e) => return Ok((e.status, add_form(&app, &user, &form, &e.message)?).into_response()),
    };
    Ok(people_page("People added").show(&app, &user, html! {
        (heading("Done", "", html! { a class="btn primary" href="/news/people" { "Show subscribers" } }))
        div class="stats" {
            (stat("Added", &done.added.to_string()))
            (stat("Already known", &done.updated.to_string()))
            (stat("Unsubscribed before", &done.left.to_string()))
            (stat("Not understood", &done.bad.len().to_string()))
        }
        @if done.left > 0 { p class="muted small" { "People who unsubscribed stay unsubscribed." } br; }
        @if !done.bad.is_empty() { div class="card" {
            h2 { "Lines without a valid address" }
            @for line in done.bad.iter().take(MOST_ROWS) { p { (line) } }
        } }
    }).into_response())
}

fn load_person(app: &App, id: u64) -> Result<Person> {
    app.db.read(|r| require(r.get(PEOPLE, id)?, "Subscriber"))
}

fn show_person(app: &App, user: &User, person: &Person, error: &str) -> PageResult {
    let here = format!("/news/people/{}", person.id);
    let has_left = person.status == Status::Left;
    let actions = html! { div class="row" {
        @if !has_left { form method="post" action={ (here) "/unsubscribe" } { button class="btn" { "Unsubscribe" } } }
        a class="btn danger" href={ (here) "/delete" } { "Delete" }
    } };
    Ok(people_page(&person.email).show(app, user, html! {
        (heading(&person.email, "", actions))
        div class="card" { dl class="facts" {
            dt { "Status" } dd { (person_status(person.status)) }
            dt { "Agreed" } dd { @if person.agreed.is_empty() { "Not yet" } @else { (person.agreed) } }
            dt { "First seen" } dd { (Date::at(&app.config, person.created)) }
        } }
        form method="post" class="card narrow" {
            (field("Name", "name", &person.name).optional())
            @if has_left { p class="muted small" { "Only they can subscribe again, on the sign-up page." } br; }
            @else { (list_boxes(&load_lists(app)?, &person.lists)) }
            (error_text(error))
            button class="btn primary" { "Save" }
        }
    }))
}

async fn person_page(State(app): State<App>, Visitor(user): Visitor, Path(id): Path<u64>) -> PageResult {
    user.need(Role::Editor)?;
    show_person(&app, &user, &load_person(&app, id)?, "")
}

async fn person_send(State(app): State<App>, Visitor(user): Visitor, Path(id): Path<u64>, Form(form): Form<Fields>) -> PageResult<Response> {
    let change = PersonChange { name: value(&form, "name").into(), lists: picked(&form) };
    match update_person(State(app.clone()), user.clone(), Path(id), Json(change)).await {
        Ok(_) => Ok(Redirect::to("/news/people").into_response()),
        Err(e) => {
            user.need(Role::Editor)?;
            let person = Person { name: value(&form, "name").into(), lists: picked(&form), ..load_person(&app, id)? };
            Ok((e.status, show_person(&app, &user, &person, &e.message)?).into_response())
        }
    }
}

async fn unsubscribe_send(State(app): State<App>, Visitor(user): Visitor, Path(id): Path<u64>) -> PageResult<Redirect> {
    let _ = unsubscribe(State(app), user, Path(id)).await?;
    Ok(Redirect::to(&format!("/news/people/{id}")))
}

async fn delete_person_page(State(app): State<App>, Visitor(user): Visitor, Path(id): Path<u64>) -> PageResult {
    user.need(Role::Editor)?;
    let person = load_person(&app, id)?;
    let text = "Everything about this person is deleted, also that they unsubscribed. If they only want no more email, unsubscribe them instead.";
    Ok(people_page("Delete subscriber").show(&app, &user, confirm(&format!("Delete {}?", person.email), text, "Delete", &format!("/news/people/{id}"))))
}

async fn delete_person_send(State(app): State<App>, Visitor(user): Visitor, Path(id): Path<u64>) -> PageResult<Redirect> {
    let _ = delete_person(State(app), user, Path(id)).await?;
    Ok(Redirect::to("/news/people"))
}

fn list_form(app: &App, user: &User, list: &List, id: Option<u64>, error: &str) -> Markup {
    let title = if id.is_some() { "Edit list" } else { "New list" };
    let delete = html! { @if let Some(id) = id { a class="btn danger" href={ "/news/lists/" (id) "/delete" } { "Delete" } } };
    people_page(title).show(app, user, html! {
        (heading(title, "", delete))
        form method="post" class="card narrow" {
            (field("Name", "name", &list.name))
            (field("Description", "about", &list.about).hint("What people get and how often, shown on the sign-up page").optional())
            (checkbox("People can sign up on the public page", "open", list.open))
            (error_text(error))
            div class="row" { button class="btn primary" { "Save" } a class="btn" href="/news/people" { "Cancel" } }
        }
    })
}

fn load_list(app: &App, id: u64) -> Result<List> {
    app.db.read(|r| require(r.get(LISTS, id)?, "List"))
}

async fn new_list(State(app): State<App>, Visitor(user): Visitor) -> PageResult {
    user.need(Role::Editor)?;
    Ok(list_form(&app, &user, &List { id: 0, name: String::new(), about: String::new(), open: true }, None, ""))
}

async fn edit_list(State(app): State<App>, Visitor(user): Visitor, Path(id): Path<u64>) -> PageResult {
    user.need(Role::Editor)?;
    Ok(list_form(&app, &user, &load_list(&app, id)?, Some(id), ""))
}

fn save_list_form(app: &App, user: &User, id: Option<u64>, form: &Fields) -> PageResult<Response> {
    user.need(Role::Editor)?;
    let list = List { id: 0, name: value(form, "name").into(), about: value(form, "about").into(), open: form.contains_key("open") };
    Ok(match save_list(app, user, id, list.clone()) {
        Ok(_) => Redirect::to("/news/people").into_response(),
        Err(e) => (e.status, list_form(app, user, &list, id, &e.message)).into_response(),
    })
}

async fn new_list_send(State(app): State<App>, Visitor(user): Visitor, Form(form): Form<Fields>) -> PageResult<Response> {
    save_list_form(&app, &user, None, &form)
}

async fn edit_list_send(State(app): State<App>, Visitor(user): Visitor, Path(id): Path<u64>, Form(form): Form<Fields>) -> PageResult<Response> {
    save_list_form(&app, &user, Some(id), &form)
}

async fn delete_list_page(State(app): State<App>, Visitor(user): Visitor, Path(id): Path<u64>) -> PageResult {
    user.need(Role::Editor)?;
    let list = load_list(&app, id)?;
    let text = "The people stay, but they are no longer on this list. This can't be undone.";
    Ok(people_page("Delete list").show(&app, &user, confirm(&format!("Delete {}?", list.name), text, "Delete", &format!("/news/lists/{id}"))))
}

async fn delete_list_send(State(app): State<App>, Visitor(user): Visitor, Path(id): Path<u64>) -> PageResult<Redirect> {
    let _ = delete_list(State(app), user, Path(id)).await?;
    Ok(Redirect::to("/news/people"))
}

pub fn routes() -> Router<App> {
    Router::new()
        .route("/news", get(letters))
        .route("/news/new", get(new_letter).post(new_letter_send))
        .route("/news/{id}", get(letter_page))
        .route("/news/{id}/edit", get(edit_letter).post(edit_letter_send))
        .route("/news/{id}/preview", get(preview))
        .route("/news/{id}/test", post(test_send))
        .route("/news/{id}/send", get(send_page).post(send_send))
        .route("/news/{id}/stop", post(stop_send))
        .route("/news/{id}/copy", post(copy_send))
        .route("/news/{id}/delete", get(delete_letter).post(delete_letter_send))
        .route("/news/people", get(people))
        .route("/news/people/add", get(add_page).post(add_send))
        .route("/news/people/export.csv", get(export))
        .route("/news/people/{id}", get(person_page).post(person_send))
        .route("/news/people/{id}/unsubscribe", post(unsubscribe_send))
        .route("/news/people/{id}/delete", get(delete_person_page).post(delete_person_send))
        .route("/news/lists/new", get(new_list).post(new_list_send))
        .route("/news/lists/{id}", get(edit_list).post(edit_list_send))
        .route("/news/lists/{id}/delete", get(delete_list_page).post(delete_list_send))
}
