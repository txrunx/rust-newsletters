//! Newsletters: lists of people who agreed to get email, and the letters sent to them.

mod letter;
mod pages;
mod public;
mod send;
#[cfg(test)]
mod tests;

pub use pages::MENU;
pub use send::send_letters;

use crate::auth::{random_token, Role, User};
use crate::config::Config;
use crate::date::Date;
use crate::db::{require, Reader, Writer};
use crate::error::{AppError, Result};
use crate::input::{email, required, text};
use crate::mail::Mailer;
use crate::{now_ms, App};
use axum::extract::{Path, State};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use redb::{ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Mutex;

const LISTS: &str = "news_lists";
const PEOPLE: &str = "news_people";
/// email -> person
const EMAILS: TableDefinition<&str, u64> = TableDefinition::new("news_emails");
/// The secret in a person's confirm and unsubscribe links -> person
const TOKENS: TableDefinition<&str, u64> = TableDefinition::new("news_tokens");

/// Someone who never confirms is forgotten after this many days.
const CONFIRM_DAYS: u64 = 7;
const MOST_LISTS: usize = 50;
const MOST_IMPORTED: usize = 20_000;

pub struct Engine {
    mailer: Option<Mailer>,
    /// The current hour and how many sign-up emails it had, so nobody can misuse the form to flood others.
    signups: Mutex<(u64, u32)>,
}

impl Engine {
    pub fn new(config: &Config) -> std::result::Result<Self, String> {
        let mailer = if config.apps.news { Mailer::new(config)? } else { None };
        Ok(Self { mailer, signups: Mutex::default() })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct List {
    #[serde(default)]
    id: u64,
    name: String,
    /// Shown on the public sign-up page.
    #[serde(default)]
    about: String,
    /// Whether people can sign up by themselves.
    #[serde(default)]
    open: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// Signed up, but hasn't confirmed by email yet.
    Waiting,
    Active,
    /// Unsubscribed. Kept so an import can't add them again.
    Left,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Person {
    id: u64,
    email: String,
    name: String,
    status: Status,
    lists: Vec<u64>,
    /// Lists they asked for and still have to confirm.
    wanted: Vec<u64>,
    /// How and when they agreed.
    agreed: String,
    created: u64,
    /// When the last confirmation email went out.
    asked: u64,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    token: String,
}

pub fn create_tables(w: &Writer) -> Result<()> {
    w.0.open_table(EMAILS)?;
    w.0.open_table(TOKENS)?;
    send::create_tables(w)
}

fn person_by(w: &Writer, table: TableDefinition<&str, u64>, key: &str) -> Result<Option<Person>> {
    let id = w.0.open_table(table)?.get(key)?.map(|v| v.value());
    id.map_or(Ok(None), |id| w.get(PEOPLE, id))
}

fn new_person(w: &Writer, address: String, name: String, status: Status) -> Result<Person> {
    let person = Person {
        id: w.next_id(PEOPLE)?, email: address, name, status, lists: vec![], wanted: vec![],
        agreed: String::new(), created: now_ms(), asked: 0, token: random_token()?,
    };
    w.0.open_table(EMAILS)?.insert(person.email.as_str(), person.id)?;
    w.0.open_table(TOKENS)?.insert(person.token.as_str(), person.id)?;
    Ok(person)
}

fn erase(w: &Writer, person: &Person) -> Result<()> {
    w.0.open_table(EMAILS)?.remove(person.email.as_str())?;
    w.0.open_table(TOKENS)?.remove(person.token.as_str())?;
    send::forget_person(w, person.id)?;
    w.delete(PEOPLE, person.id)?;
    Ok(())
}

/// Emails are compared without upper case, and need a name on both sides of the @.
fn clean_email(value: &str) -> Result<String> {
    let address = email(value)?.to_lowercase();
    if address.parse::<lettre::Address>().is_ok() { Ok(address) } else { Err(AppError::invalid("Enter a valid email address")) }
}

/// Keeps the ids that exist, once each.
fn known_lists(w: &Writer, ids: &[u64]) -> Result<Vec<u64>> {
    let lists: Vec<List> = w.list(LISTS)?;
    Ok(lists.iter().map(|l| l.id).filter(|id| ids.contains(id)).collect())
}

fn join_lists(into: &mut Vec<u64>, more: &[u64]) {
    into.extend_from_slice(more);
    into.sort_unstable();
    into.dedup();
}

pub fn forget_unconfirmed(app: &App) -> Result<()> {
    let oldest = now_ms().saturating_sub(CONFIRM_DAYS * 86_400_000);
    let is_old = |p: &Person| p.status == Status::Waiting && p.asked.max(p.created) < oldest;
    if !app.db.read(|r| Ok(r.list::<Person>(PEOPLE)?.iter().any(is_old)))? {
        return Ok(());
    }
    app.db.write(|w| w.list::<Person>(PEOPLE)?.iter().filter(|p| is_old(p)).try_for_each(|p| erase(w, p)))
}

// Lists

async fn all_lists(State(app): State<App>, user: User) -> Result<Json<Vec<List>>> {
    user.need(Role::Editor)?;
    app.db.read(|r| r.list(LISTS)).map(Json)
}

/// `id` is None for a new list.
fn save_list(app: &App, user: &User, id: Option<u64>, mut list: List) -> Result<List> {
    user.need(Role::Editor)?;
    list.name = required(&list.name, "Name", 80)?;
    list.about = text(&list.about, "Description", 300)?;
    app.db.write(|w| {
        let others: Vec<List> = w.list(LISTS)?;
        if others.iter().any(|l| Some(l.id) != id && l.name.to_lowercase() == list.name.to_lowercase()) {
            return Err(AppError::conflict("There is already a list with this name"));
        }
        list.id = match id {
            Some(id) => require(w.get::<List>(LISTS, id)?, "List")?.id,
            None if others.len() >= MOST_LISTS => return Err(AppError::invalid(format!("There can be at most {MOST_LISTS} lists"))),
            None => w.next_id(LISTS)?,
        };
        w.put(LISTS, list.id, &list)?;
        Ok(list)
    })
}

async fn create_list(State(app): State<App>, user: User, Json(list): Json<List>) -> Result<Json<List>> {
    save_list(&app, &user, None, list).map(Json)
}

async fn update_list(State(app): State<App>, user: User, Path(id): Path<u64>, Json(list): Json<List>) -> Result<Json<List>> {
    save_list(&app, &user, Some(id), list).map(Json)
}

async fn delete_list(State(app): State<App>, user: User, Path(id): Path<u64>) -> Result<Json<Value>> {
    user.need(Role::Editor)?;
    app.db.write(|w| {
        require(w.get::<List>(LISTS, id)?, "List")?;
        for mut person in w.list::<Person>(PEOPLE)?.into_iter().filter(|p| p.lists.contains(&id) || p.wanted.contains(&id)) {
            person.lists.retain(|l| *l != id);
            person.wanted.retain(|l| *l != id);
            w.put(PEOPLE, person.id, &person)?;
        }
        send::forget_list(w, id)?;
        w.delete(LISTS, id)?;
        Ok(Json(json!({ "deleted": id })))
    })
}

// People

#[derive(Deserialize)]
struct NewPeople {
    /// One person per line: "email" or "email, name".
    people: String,
    lists: Vec<u64>,
    /// How these people agreed, like "Paper form at the counter".
    agreed: String,
}

#[derive(Debug, Default, Serialize)]
struct Imported {
    added: u32,
    /// Already known, and put on the chosen lists.
    updated: u32,
    /// Unsubscribed before, so they were left alone.
    left: u32,
    /// Lines without a valid address.
    bad: Vec<String>,
}

fn import(app: &App, user: &User, new: &NewPeople) -> Result<Imported> {
    user.need(Role::Editor)?;
    let how = required(&new.agreed, "How they agreed", 200)?;
    let agreed = format!("{how} (added {} by {})", Date::today(&app.config), user.name);
    let lines: Vec<&str> = new.people.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    if lines.is_empty() || lines.len() > MOST_IMPORTED {
        return Err(AppError::invalid(format!("Enter 1 to {MOST_IMPORTED} people, one per line")));
    }
    app.db.write(|w| {
        let lists = known_lists(w, &new.lists)?;
        if lists.is_empty() {
            return Err(AppError::invalid("Choose at least one list"));
        }
        let mut result = Imported::default();
        for line in lines {
            let (address, name) = line.split_once([',', ';', '\t']).unwrap_or((line, ""));
            let unquoted = |s: &str| s.trim().trim_matches('"').trim().to_owned();
            let (Ok(address), Ok(name)) = (clean_email(&unquoted(address)), text(&unquoted(name), "Name", 100)) else {
                result.bad.push(line.chars().take(100).collect());
                continue;
            };
            let mut person = match person_by(w, EMAILS, &address)? {
                Some(person) if person.status == Status::Left => { result.left += 1; continue }
                Some(person) => { result.updated += 1; person }
                None => { result.added += 1; new_person(w, address, name.clone(), Status::Active)? }
            };
            if person.name.is_empty() {
                person.name = name;
            }
            if person.agreed.is_empty() || person.status == Status::Waiting {
                person.agreed.clone_from(&agreed);
            }
            person.status = Status::Active;
            person.wanted.clear();
            join_lists(&mut person.lists, &lists);
            w.put(PEOPLE, person.id, &person)?;
        }
        Ok(result)
    })
}

async fn add_people(State(app): State<App>, user: User, Json(new): Json<NewPeople>) -> Result<Json<Imported>> {
    import(&app, &user, &new).map(Json)
}

fn load_people(r: &Reader) -> Result<Vec<Person>> {
    let mut people: Vec<Person> = r.list(PEOPLE)?;
    people.iter_mut().for_each(|p| p.token.clear()); // Only the person gets this.
    people.sort_by(|a, b| a.email.cmp(&b.email));
    Ok(people)
}

async fn all_people(State(app): State<App>, user: User) -> Result<Json<Vec<Person>>> {
    user.need(Role::Editor)?;
    app.db.read(load_people).map(Json)
}

#[derive(Deserialize)]
struct PersonChange {
    name: String,
    lists: Vec<u64>,
}

fn change_person(app: &App, user: &User, id: u64, change: impl FnOnce(&Writer, &mut Person) -> Result<()>) -> Result<Json<Value>> {
    user.need(Role::Editor)?;
    app.db.write(|w| {
        let mut person: Person = require(w.get(PEOPLE, id)?, "Subscriber")?;
        change(w, &mut person)?;
        w.put(PEOPLE, id, &person)?;
        Ok(Json(json!({ "saved": id })))
    })
}

async fn update_person(State(app): State<App>, user: User, Path(id): Path<u64>, Json(new): Json<PersonChange>) -> Result<Json<Value>> {
    change_person(&app, &user, id, |w, person| {
        person.name = text(&new.name, "Name", 100)?;
        if person.status == Status::Left && !new.lists.is_empty() {
            return Err(AppError::conflict("This person unsubscribed. Only they can sign up again, on the sign-up page"));
        }
        person.lists = known_lists(w, &new.lists)?;
        Ok(())
    })
}

/// Also used when people unsubscribe by themselves.
fn leave(person: &mut Person) {
    person.status = Status::Left;
    person.lists.clear();
    person.wanted.clear();
}

async fn unsubscribe(State(app): State<App>, user: User, Path(id): Path<u64>) -> Result<Json<Value>> {
    change_person(&app, &user, id, |_, person| { leave(person); Ok(()) })
}

async fn delete_person(State(app): State<App>, user: User, Path(id): Path<u64>) -> Result<Json<Value>> {
    user.need(Role::Editor)?;
    app.db.write(|w| {
        erase(w, &require(w.get(PEOPLE, id)?, "Subscriber")?)?;
        Ok(Json(json!({ "deleted": id })))
    })
}

pub fn routes() -> Router<App> {
    Router::new()
        .route("/api/news/lists", get(all_lists).post(create_list))
        .route("/api/news/lists/{id}", put(update_list).delete(delete_list))
        .route("/api/news/people", get(all_people).post(add_people))
        .route("/api/news/people/{id}", put(update_person).delete(delete_person))
        .route("/api/news/people/{id}/unsubscribe", post(unsubscribe))
        .merge(send::routes())
        .merge(pages::routes())
        .merge(public::routes())
}
