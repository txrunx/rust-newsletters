//! Newsletters and the queue that sends them, one person at a time.

use super::*;
use crate::mail::{Mail, Problem};
use std::time::Duration;

const LETTERS: &str = "news_letters";
/// (letter, person), for everyone who hasn't had their turn.
const QUEUE: TableDefinition<(u64, u64), ()> = TableDefinition::new("news_queue");
/// (letter, person) -> how it went, and why it failed.
const RESULTS: TableDefinition<(u64, u64), (u8, &str)> = TableDefinition::new("news_results");

/// Noted before sending. It stays when the program stops at that moment: the email may
/// have gone out, and nobody should get it twice.
const TRIED: u8 = 0;
const SENT: u8 = 1;
const FAILED: u8 = 2;

/// So many refused addresses in a row mean the sender is the problem.
const FAILURES_TO_STOP: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Stage {
    Draft,
    Sending,
    Stopped,
    Sent,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Letter {
    pub id: u64,
    pub created: u64,
    #[serde(flatten)]
    pub draft: Draft,
    pub stage: Stage,
    /// When sending began.
    pub started: Option<u64>,
    /// Why sending stopped by itself.
    pub problem: Option<String>,
    /// Refused addresses since the last one that worked.
    #[serde(default)]
    failures: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Draft {
    pub subject: String,
    /// Markdown.
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub lists: Vec<u64>,
}

#[derive(Debug, Default, Serialize)]
pub struct Progress {
    pub waiting: u64,
    pub sent: u64,
    pub failed: u64,
    /// The program was stopped at that moment, so nobody knows.
    pub unclear: u64,
}

pub fn create_tables(w: &Writer) -> Result<()> {
    w.0.open_table(QUEUE)?;
    w.0.open_table(RESULTS)?;
    Ok(())
}

pub fn forget_person(w: &Writer, person: u64) -> Result<()> {
    w.0.open_table(QUEUE)?.retain(|(_, p), ()| p != person)?;
    // The reason of a failure can contain the address.
    w.0.open_table(RESULTS)?.retain(|(_, p), _| p != person)?;
    Ok(())
}

pub fn forget_list(w: &Writer, list: u64) -> Result<()> {
    for mut letter in w.list::<Letter>(LETTERS)?.into_iter().filter(|l| l.draft.lists.contains(&list)) {
        if letter.stage == Stage::Sending {
            return Err(AppError::conflict("A newsletter is being sent to this list. Wait until it's done"));
        }
        letter.draft.lists.retain(|l| *l != list);
        w.put(LETTERS, letter.id, &letter)?;
    }
    Ok(())
}

pub fn load_letter(r: &Reader, id: u64) -> Result<Letter> {
    require(r.get(LETTERS, id)?, "Newsletter")
}

/// Newest first.
pub fn load_letters(r: &Reader) -> Result<Vec<(Letter, Progress)>> {
    let letters: Vec<Letter> = r.list(LETTERS)?;
    letters.into_iter().rev().map(|l| { let p = progress(r, l.id)?; Ok((l, p)) }).collect()
}

pub fn progress(r: &Reader, letter: u64) -> Result<Progress> {
    let all = (letter, 0)..=(letter, u64::MAX);
    let mut progress = Progress { waiting: r.0.open_table(QUEUE)?.range(all.clone())?.count() as u64, ..Default::default() };
    for row in r.0.open_table(RESULTS)?.range(all)? {
        match row?.1.value().0 {
            SENT => progress.sent += 1,
            FAILED => progress.failed += 1,
            _ => progress.unclear += 1,
        }
    }
    Ok(progress)
}

/// Email and reason of everyone whose address was refused.
pub fn failures(r: &Reader, letter: u64) -> Result<Vec<(u64, String, String)>> {
    let mut failures = Vec::new();
    for row in r.0.open_table(RESULTS)?.range((letter, 0)..=(letter, u64::MAX))? {
        let (key, result) = row?;
        let ((_, person), (state, reason)) = (key.value(), result.value());
        if let (FAILED, Some(person)) = (state, r.get::<Person>(PEOPLE, person)?) {
            failures.push((person.id, person.email, reason.to_owned()));
        }
    }
    Ok(failures)
}

/// How many people a letter to these lists would reach.
pub fn audience(people: &[Person], lists: &[u64]) -> usize {
    people.iter().filter(|p| gets(p, lists)).count()
}

fn gets(person: &Person, lists: &[u64]) -> bool {
    person.status == Status::Active && person.lists.iter().any(|l| lists.contains(l))
}

/// What still has to be set in `client.toml` before anything can be sent.
pub fn missing_settings(app: &App) -> Vec<&'static str> {
    let config = &app.config;
    let needed = [
        (app.apps.news.mailer.is_none(), "[mail]: your mail server"),
        (config.server.site.is_empty(), "site under [server]: the public address, for the unsubscribe link"),
        (config.news.address.is_empty(), "address under [news]: your postal address"),
    ];
    needed.into_iter().filter(|(missing, _)| *missing).map(|(_, text)| text).collect()
}

pub fn mailer(app: &App) -> Result<&Mailer> {
    match (&app.apps.news.mailer, missing_settings(app).as_slice()) {
        (Some(mailer), []) => Ok(mailer),
        (_, missing) => Err(AppError::conflict(format!("Set this in client.toml first: {}", missing.join("; ")))),
    }
}

fn leave_link(app: &App, token: &str) -> String {
    format!("{}/news/leave/{token}", app.config.server.site)
}

fn clean_draft(w: &Writer, mut draft: Draft) -> Result<Draft> {
    draft.subject = required(&draft.subject, "Subject", 150)?;
    if draft.subject.chars().any(char::is_control) {
        return Err(AppError::invalid("The subject must be one line"));
    }
    draft.body = text(&draft.body, "The text", 50_000)?;
    draft.lists = known_lists(w, &draft.lists)?;
    Ok(draft)
}

pub fn create(app: &App, user: &User, draft: Draft) -> Result<Letter> {
    user.need(Role::Editor)?;
    app.db.write(|w| {
        let draft = clean_draft(w, draft)?;
        let letter = Letter { id: w.next_id(LETTERS)?, created: now_ms(), draft, stage: Stage::Draft, started: None, problem: None, failures: 0 };
        w.put(LETTERS, letter.id, &letter)?;
        Ok(letter)
    })
}

pub fn change(app: &App, user: &User, id: u64, change: impl FnOnce(&Writer, &mut Letter) -> Result<()>) -> Result<Letter> {
    user.need(Role::Editor)?;
    app.db.write(|w| {
        let mut letter: Letter = require(w.get(LETTERS, id)?, "Newsletter")?;
        change(w, &mut letter)?;
        w.put(LETTERS, id, &letter)?;
        Ok(letter)
    })
}

pub fn update(app: &App, user: &User, id: u64, draft: Draft) -> Result<Letter> {
    change(app, user, id, |w, letter| {
        if letter.stage != Stage::Draft {
            return Err(AppError::conflict("This newsletter was already sent, so it can't be changed"));
        }
        letter.draft = clean_draft(w, draft)?;
        Ok(())
    })
}

pub fn remove(app: &App, user: &User, id: u64) -> Result<()> {
    user.need(Role::Editor)?;
    app.db.write(|w| {
        let letter: Letter = require(w.get(LETTERS, id)?, "Newsletter")?;
        if letter.stage == Stage::Sending {
            return Err(AppError::conflict("Stop sending first"));
        }
        let all = (id, 0)..=(id, u64::MAX);
        w.0.open_table(QUEUE)?.retain_in(all.clone(), |_, ()| false)?;
        w.0.open_table(RESULTS)?.retain_in(all, |_, _| false)?;
        w.delete(LETTERS, id)?;
        Ok(())
    })
}

/// Begins sending, or goes on after a stop.
pub fn start(app: &App, user: &User, id: u64) -> Result<Letter> {
    user.need(Role::Editor)?;
    mailer(app)?;
    change(app, user, id, |w, letter| {
        match letter.stage {
            Stage::Draft => {
                if letter.draft.body.is_empty() {
                    return Err(AppError::invalid("The newsletter has no text yet"));
                }
                let mut queue = w.0.open_table(QUEUE)?;
                let people: Vec<Person> = w.list(PEOPLE)?;
                let readers: Vec<&Person> = people.iter().filter(|p| gets(p, &letter.draft.lists)).collect();
                if readers.is_empty() {
                    return Err(AppError::invalid("Nobody would get this newsletter. Choose a list with active subscribers"));
                }
                for person in readers {
                    queue.insert((id, person.id), ())?;
                }
                letter.started = Some(now_ms());
            }
            Stage::Stopped => (letter.problem, letter.failures) = (None, 0),
            Stage::Sending | Stage::Sent => return Err(AppError::conflict("This newsletter was already sent")),
        }
        letter.stage = Stage::Sending;
        Ok(())
    })
}

pub fn stop(app: &App, user: &User, id: u64) -> Result<Letter> {
    change(app, user, id, |_, letter| {
        if letter.stage != Stage::Sending {
            return Err(AppError::conflict("This newsletter isn't being sent"));
        }
        letter.stage = Stage::Stopped;
        Ok(())
    })
}

/// Sends the letter as it is now to the person who asks, marked as a test.
pub async fn send_test(app: &App, user: &User, id: u64) -> Result<()> {
    user.need(Role::Editor)?;
    let mailer = mailer(app)?;
    let letter = app.db.read(|r| load_letter(r, id))?;
    let person = (user.email.as_str(), user.name.as_str(), "test");
    deliver(app, mailer, &letter, person, "Test: ").await.map_err(|e| AppError::conflict(format!("Not sent: {}", e.text())))
}

async fn deliver(app: &App, mailer: &Mailer, letter: &Letter, (to, name, token): (&str, &str, &str), prefix: &str) -> std::result::Result<(), Problem> {
    let leave = leave_link(app, token);
    mailer.send(Mail {
        to, name, subject: &format!("{prefix}{}", letter.draft.subject),
        text: letter::text(&app.config, &letter.draft.body, name, &leave),
        html: letter::html(&app.config, &letter.draft.body, name, &leave),
        leave: Some(&leave),
    }).await
}

/// Takes the next person from the queue. None when nothing is left to do.
fn next(app: &App) -> Result<Option<(Letter, Person)>> {
    let is_sending = |l: &Letter| l.stage == Stage::Sending;
    if !app.db.read(|r| Ok(r.list::<Letter>(LETTERS)?.iter().any(is_sending)))? {
        return Ok(None);
    }
    app.db.write(|w| {
        let mut queue = w.0.open_table(QUEUE)?;
        for mut letter in w.list::<Letter>(LETTERS)?.into_iter().filter(is_sending) {
            loop {
                let Some(id) = queue.range((letter.id, 0)..=(letter.id, u64::MAX))?.next().transpose()?.map(|(key, _)| key.value().1) else { break };
                queue.remove((letter.id, id))?;
                // They may have unsubscribed since sending began.
                if let Some(person) = w.get::<Person>(PEOPLE, id)?.filter(|p| gets(p, &letter.draft.lists)) {
                    w.0.open_table(RESULTS)?.insert((letter.id, id), (TRIED, ""))?;
                    return Ok(Some((letter, person)));
                }
            }
            letter.stage = Stage::Sent;
            w.put(LETTERS, letter.id, &letter)?;
        }
        Ok(None)
    })
}

/// Sends one email. Returns whether there was one to send.
pub async fn send_next(app: &App) -> Result<bool> {
    let Ok(mailer) = mailer(app) else { return Ok(false) };
    let Some((letter, person)) = next(app)? else { return Ok(false) };
    let result = deliver(app, mailer, &letter, (&person.email, &person.name, &person.token), "").await;
    app.db.write(|w| {
        let key = (letter.id, person.id);
        // Read again: someone may have stopped it meanwhile.
        let mut letter: Letter = require(w.get(LETTERS, letter.id)?, "Newsletter")?;
        if w.get::<Person>(PEOPLE, person.id)?.is_none() {
            return Ok(()); // Deleted meanwhile, so nothing about them is kept.
        }
        let mut results = w.0.open_table(RESULTS)?;
        match &result {
            Ok(()) => {
                results.insert(key, (SENT, ""))?;
                letter.failures = 0;
            }
            Err(Problem::Address(reason)) => {
                results.insert(key, (FAILED, reason.as_str()))?;
                letter.failures += 1;
                if letter.failures >= FAILURES_TO_STOP {
                    letter.stage = Stage::Stopped;
                    letter.problem = Some(format!("{FAILURES_TO_STOP} addresses in a row were refused. The last answer: {reason}"));
                }
            }
            Err(Problem::Server(reason)) => {
                results.remove(key)?;
                w.0.open_table(QUEUE)?.insert(key, ())?;
                letter.stage = Stage::Stopped;
                letter.problem = Some(reason.clone());
            }
        }
        w.put(LETTERS, letter.id, &letter)
    })?;
    Ok(true)
}

pub async fn send_letters(app: App) {
    let pause = Duration::from_millis(60_000 / u64::from(app.config.news.per_minute));
    loop {
        let sent = send_next(&app).await.unwrap_or_else(|e| {
            eprintln!("sending a newsletter failed: {}", e.message);
            false
        });
        tokio::time::sleep(if sent { pause } else { Duration::from_secs(1) }).await;
    }
}

async fn list(State(app): State<App>, user: User) -> Result<Json<Vec<Value>>> {
    user.need(Role::Editor)?;
    let letters = app.db.read(load_letters)?;
    Ok(Json(letters.iter().map(|(letter, progress)| json!({ "letter": letter, "progress": progress })).collect()))
}

async fn show_one(State(app): State<App>, user: User, Path(id): Path<u64>) -> Result<Json<Value>> {
    user.need(Role::Editor)?;
    app.db.read(|r| Ok(Json(json!({ "letter": load_letter(r, id)?, "progress": progress(r, id)? }))))
}

async fn create_one(State(app): State<App>, user: User, Json(draft): Json<Draft>) -> Result<Json<Letter>> {
    create(&app, &user, draft).map(Json)
}

async fn update_one(State(app): State<App>, user: User, Path(id): Path<u64>, Json(draft): Json<Draft>) -> Result<Json<Letter>> {
    update(&app, &user, id, draft).map(Json)
}

async fn remove_one(State(app): State<App>, user: User, Path(id): Path<u64>) -> Result<Json<Value>> {
    remove(&app, &user, id)?;
    Ok(Json(json!({ "deleted": id })))
}

async fn start_one(State(app): State<App>, user: User, Path(id): Path<u64>) -> Result<Json<Letter>> {
    start(&app, &user, id).map(Json)
}

async fn stop_one(State(app): State<App>, user: User, Path(id): Path<u64>) -> Result<Json<Letter>> {
    stop(&app, &user, id).map(Json)
}

async fn test_one(State(app): State<App>, user: User, Path(id): Path<u64>) -> Result<Json<Value>> {
    send_test(&app, &user, id).await?;
    Ok(Json(json!({ "sent_to": user.email })))
}

pub fn routes() -> Router<App> {
    Router::new()
        .route("/api/news/letters", get(list).post(create_one))
        .route("/api/news/letters/{id}", get(show_one).put(update_one).delete(remove_one))
        .route("/api/news/letters/{id}/send", post(start_one))
        .route("/api/news/letters/{id}/stop", post(stop_one))
        .route("/api/news/letters/{id}/test", post(test_one))
}
