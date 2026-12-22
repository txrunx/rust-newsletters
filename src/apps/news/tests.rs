use super::send::send_next;
use crate::tests::{server_with, Server};
use reqwest::Method;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

type Inbox = Arc<Mutex<Vec<(String, String)>>>;

/// A mail server that keeps what it gets. It refuses "refused…" and is out of order for "broken…".
async fn mail_server() -> (u16, Inbox) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let inbox = Inbox::default();
    let kept = inbox.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(talk(stream, kept.clone()));
        }
    });
    (port, inbox)
}

async fn talk(stream: TcpStream, inbox: Inbox) -> Option<()> {
    let (read, mut write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();
    write.write_all(b"220 test\r\n").await.ok()?;
    let mut to = String::new();
    while let Some(line) = lines.next_line().await.ok()? {
        let answer = match line.split([' ', ':']).next().unwrap_or("") {
            "RCPT" => {
                to = line.split(['<', '>']).nth(1)?.to_owned();
                if to.starts_with("refused") { "550 no such person" } else if to.starts_with("broken") { "451 try later" } else { "250 ok" }
            }
            "DATA" => {
                write.write_all(b"354 go on\r\n").await.ok()?;
                let mut mail = String::new();
                while let Some(line) = lines.next_line().await.ok()?.filter(|l| l != ".") {
                    // Undo the encoding that keeps lines short.
                    match line.strip_suffix('=') { Some(part) => mail += part, None => { mail += &line; mail.push('\n') } }
                }
                inbox.lock().unwrap().push((to.clone(), mail.replace("=3D", "=")));
                "250 kept"
            }
            _ => "250 ok",
        };
        write.write_all(format!("{answer}\r\n").as_bytes()).await.ok()?;
    }
    Some(())
}

struct Setup { s: Server, admin: String, inbox: Inbox }

impl Setup {
    async fn new() -> Self {
        let (port, inbox) = mail_server().await;
        let s = server_with(&format!(
            "[server]\nsite = \"https://news.example\"\n[news]\naddress = \"1 Quay St\"\n\
             [mail]\nserver = \"127.0.0.1\"\nport = {port}\nsecurity = \"none\"\nfrom = \"Test <hello@news.example>\""
        )).await;
        let admin = s.setup().await;
        let this = Self { s, admin, inbox };
        this.post("/api/news/lists", json!({ "name": "News", "open": true })).await;
        this
    }

    async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        let (status, answer, _) = self.s.call(&self.admin, Method::POST, path, body).await;
        (status, answer)
    }

    async fn get(&self, path: &str) -> Value {
        self.s.call(&self.admin, Method::GET, path, Value::Null).await.1
    }

    async fn add(&self, people: &str) -> Value {
        self.post("/api/news/people", json!({ "people": people, "lists": [1], "agreed": "Paper form" })).await.1
    }

    /// Writes letter 1 and starts sending it.
    async fn start(&self) -> u16 {
        self.post("/api/news/letters", json!({ "subject": "Hello", "body": "Hi {name|friend}", "lists": [1] })).await;
        self.post("/api/news/letters/1/send", Value::Null).await.0
    }

    async fn send_all(&self) {
        while send_next(&self.s.app).await.unwrap() {}
    }

    async fn progress(&self) -> Value {
        self.get("/api/news/letters/1").await["progress"].clone()
    }

    fn receivers(&self) -> Vec<String> {
        self.inbox.lock().unwrap().iter().map(|(to, _)| to.clone()).collect()
    }

    /// The path of the first link in the last email that starts like this.
    fn link(&self, start: &str) -> String {
        let inbox = self.inbox.lock().unwrap();
        let mail = &inbox.last().unwrap().1;
        let from = mail.find(start).unwrap_or_else(|| panic!("no {start} in {mail}"));
        mail[from..from + start.len() + 64].to_owned()
    }

    /// Sends a form and returns the page that comes back.
    async fn send_form(&self, cookie: &str, path: &str, form: &'static str) -> (u16, String) {
        let request = self.s.request(cookie, Method::POST, path).header("content-type", "application/x-www-form-urlencoded");
        let answer = request.body(form).send().await.unwrap();
        (answer.status().as_u16(), answer.text().await.unwrap())
    }

    async fn sign_up(&self, form: &'static str) -> (u16, String) {
        let answer = self.send_form("", "/news/join", form).await;
        // The confirmation is sent in the background.
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        answer
    }
}

#[tokio::test]
async fn everyone_on_the_list_gets_it_once() {
    let t = Setup::new().await;
    t.add("ann@a.example, Ann\nBob@B.example\nann@a.example").await;
    assert_eq!(t.start().await, 200);
    t.send_all().await;
    assert_eq!(t.receivers(), ["ann@a.example", "bob@b.example"]);
    assert_eq!(t.get("/api/news/letters/1").await["letter"]["stage"], "sent");
}

#[tokio::test]
async fn names_and_the_unsubscribe_button_are_in_the_email() {
    let t = Setup::new().await;
    t.add("ann@a.example, Ann").await;
    t.start().await;
    t.send_all().await;
    let mail = t.inbox.lock().unwrap()[0].1.clone();
    for part in ["Hi Ann", "1 Quay St", "List-Unsubscribe: <https://news.example/news/leave/", "List-Unsubscribe-Post: List-Unsubscribe=One-Click"] {
        assert!(mail.contains(part), "{part} is missing in {mail}");
    }
}

#[tokio::test]
async fn a_mail_program_can_unsubscribe_and_an_import_does_not_undo_it() {
    let t = Setup::new().await;
    t.add("ann@a.example").await;
    t.start().await;
    t.send_all().await;
    let (status, _) = t.send_form("", &t.link("/news/leave/"), "List-Unsubscribe=One-Click").await;
    assert_eq!(status, 200);
    assert_eq!(t.add("ann@a.example").await["left"], 1);
    assert_eq!(t.get("/api/news/people").await[0]["status"], "left");
}

#[tokio::test]
async fn opening_the_unsubscribe_link_alone_changes_nothing() {
    let t = Setup::new().await;
    t.add("ann@a.example").await;
    t.start().await;
    t.send_all().await;
    assert!(t.s.page("", &t.link("/news/leave/")).await.1.contains("ann@a.example"));
    assert_eq!(t.get("/api/news/people").await[0]["status"], "active");
}

#[tokio::test]
async fn people_who_leave_while_it_is_sending_are_skipped() {
    let t = Setup::new().await;
    t.add("ann@a.example\nbob@b.example").await;
    t.start().await;
    t.post("/api/news/people/2/unsubscribe", Value::Null).await;
    t.send_all().await;
    assert_eq!(t.receivers(), ["ann@a.example"]);
}

#[tokio::test]
async fn a_refused_address_does_not_stop_the_others() {
    let t = Setup::new().await;
    t.add("refused@a.example\nbob@b.example").await;
    t.start().await;
    t.send_all().await;
    assert_eq!(t.progress().await, json!({ "waiting": 0, "sent": 1, "failed": 1, "unclear": 0 }));
}

#[tokio::test]
async fn many_refused_addresses_in_a_row_stop_it() {
    let t = Setup::new().await;
    let people: Vec<String> = (0..9).map(|n| format!("refused{n}@a.example")).collect();
    t.add(&people.join("\n")).await;
    t.start().await;
    t.send_all().await;
    assert_eq!(t.progress().await, json!({ "waiting": 4, "sent": 0, "failed": 5, "unclear": 0 }));
}

#[tokio::test]
async fn a_broken_mail_server_stops_it_and_nobody_is_lost() {
    let t = Setup::new().await;
    t.add("ann@a.example\nbroken@b.example\ncid@c.example").await;
    t.start().await;
    t.send_all().await;
    assert_eq!(t.progress().await, json!({ "waiting": 2, "sent": 1, "failed": 0, "unclear": 0 }));
    assert!(t.get("/api/news/letters/1").await["letter"]["problem"].as_str().unwrap().contains("try later"));
}

#[tokio::test]
async fn a_newsletter_can_be_stopped_and_continued() {
    let t = Setup::new().await;
    t.add("ann@a.example\nbob@b.example").await;
    t.start().await;
    send_next(&t.s.app).await.unwrap();
    t.post("/api/news/letters/1/stop", Value::Null).await;
    t.send_all().await;
    assert_eq!(t.receivers().len(), 1);
    t.post("/api/news/letters/1/send", Value::Null).await;
    t.send_all().await;
    assert_eq!(t.receivers(), ["ann@a.example", "bob@b.example"]);
}

#[tokio::test]
async fn a_sent_newsletter_cannot_be_changed_or_sent_again() {
    let t = Setup::new().await;
    t.add("ann@a.example").await;
    t.start().await;
    t.send_all().await;
    assert_eq!(t.post("/api/news/letters/1/send", Value::Null).await.0, 409);
    let change = json!({ "subject": "New", "lists": [1] });
    assert_eq!(t.s.call(&t.admin, Method::PUT, "/api/news/letters/1", change).await.0, 409);
}

#[tokio::test]
async fn signing_up_counts_only_after_confirming() {
    let t = Setup::new().await;
    assert_eq!(t.sign_up("email=Eve%40e.example&name=Eve&list-1=on").await.0, 200);
    assert_eq!(t.start().await, 422, "nobody confirmed yet");
    let link = t.link("/news/confirm/");
    t.s.page("", &link).await;
    assert_eq!(t.get("/api/news/people").await[0]["status"], "waiting", "mail programs open links to check them");
    t.send_form("", &link, "").await;
    let people = t.get("/api/news/people").await;
    assert_eq!((&people[0]["status"], &people[0]["lists"]), (&json!("active"), &json!([1])));
}

#[tokio::test]
async fn the_sign_up_page_never_tells_who_is_subscribed() {
    let t = Setup::new().await;
    t.add("ann@a.example").await;
    let known = t.sign_up("email=ann%40a.example&list-1=on").await;
    let new = t.sign_up("email=new%40a.example&list-1=on").await;
    assert!(new.1.contains("Check your inbox"));
    assert_eq!(known, new);
    assert_eq!(t.receivers(), ["new@a.example"]);
}

#[tokio::test]
async fn the_sign_up_form_cannot_flood_an_inbox() {
    let t = Setup::new().await;
    t.sign_up("email=eve%40e.example&list-1=on").await;
    t.sign_up("email=eve%40e.example&list-1=on").await;
    t.sign_up("email=bot%40e.example&list-1=on&website=spam").await;
    assert_eq!(t.receivers(), ["eve@e.example"]);
}

#[tokio::test]
async fn closed_lists_cannot_be_joined() {
    let t = Setup::new().await;
    t.post("/api/news/lists", json!({ "name": "Staff" })).await;
    assert_eq!(t.sign_up("email=eve%40e.example&list-2=on").await.0, 422);
}

#[tokio::test]
async fn bad_lines_are_reported_and_the_rest_is_added() {
    let t = Setup::new().await;
    let answer = t.add("\"ann@a.example\";\"Ann\"\nnot an address\n@b.example").await;
    assert_eq!((&answer["added"], &answer["bad"]), (&json!(1), &json!(["not an address", "@b.example"])));
}

#[tokio::test]
async fn a_test_goes_only_to_the_writer() {
    let t = Setup::new().await;
    t.add("bob@b.example").await;
    t.post("/api/news/letters", json!({ "subject": "Hello", "body": "Hi", "lists": [1] })).await;
    assert_eq!(t.post("/api/news/letters/1/test", Value::Null).await.0, 200);
    assert_eq!(t.receivers(), ["ann@example.com"]);
}

#[tokio::test]
async fn deleting_someone_leaves_nothing_behind() {
    let t = Setup::new().await;
    t.add("refused@a.example").await;
    t.start().await;
    t.send_all().await;
    t.s.call(&t.admin, Method::DELETE, "/api/news/people/1", Value::Null).await;
    assert_eq!(t.progress().await["failed"], 0);
    assert_eq!(t.add("refused@a.example").await["added"], 1);
}

#[tokio::test]
async fn without_a_mail_server_nothing_can_be_sent() {
    let s = server_with("").await;
    let admin = s.setup().await;
    s.call(&admin, Method::POST, "/api/news/letters", json!({ "subject": "Hello" })).await;
    let (status, answer, _) = s.call(&admin, Method::POST, "/api/news/letters/1/send", Value::Null).await;
    assert_eq!(status, 409);
    assert!(answer["error"].as_str().unwrap().contains("client.toml"));
}

#[tokio::test]
async fn viewers_do_not_see_subscribers() {
    let t = Setup::new().await;
    let viewer = t.s.add_user(&t.admin, "viewer").await;
    for path in ["/api/news/people", "/api/news/letters", "/api/news/lists"] {
        assert_eq!(t.s.call(&viewer, Method::GET, path, Value::Null).await.0, 403, "{path}");
    }
}

#[tokio::test]
async fn every_page_opens() {
    let t = Setup::new().await;
    t.add("refused@a.example, Ann").await;
    t.start().await;
    t.send_all().await;
    for path in ["/news", "/news/new", "/news/1", "/news/1/edit", "/news/1/preview", "/news/1/send", "/news/1/delete", "/news/people",
        "/news/people?q=ann", "/news/people/add", "/news/people/1", "/news/people/1/delete", "/news/people/export.csv", "/news/lists/new",
        "/news/lists/1", "/news/lists/1/delete", "/news/join", "/news/leave/test"] {
        assert_eq!(t.s.page(&t.admin, path).await.0, 200, "{path}");
    }
}

#[tokio::test]
async fn a_rejected_newsletter_keeps_what_was_typed() {
    let t = Setup::new().await;
    let (status, page) = t.send_form(&t.admin, "/news/new", "subject=&body=Long+text&list-1=on").await;
    assert_eq!(status, 422);
    assert!(page.contains("Long text"));
}
