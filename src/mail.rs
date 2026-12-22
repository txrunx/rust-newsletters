//! Sends email through the mail server in `client.toml`.

use crate::config::{Config, Security};
use crate::error::{AppError, Result};
use crate::input;
use lettre::message::header::{HeaderName, HeaderValue};
use lettre::message::{Mailbox, MultiPart};
use lettre::transport::smtp::authentication::Credentials;
use lettre::transport::smtp::client::{Tls, TlsParameters};
use lettre::transport::smtp::extension::ClientId;
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
use std::time::Duration;

pub struct Mailer {
    server: AsyncSmtpTransport<Tokio1Executor>,
    from: Mailbox,
}

pub struct Mail<'a> {
    pub to: &'a str,
    pub name: &'a str,
    pub subject: &'a str,
    pub text: String,
    pub html: String,
    /// Lets mail programs show their own unsubscribe button.
    pub leave: Option<&'a str>,
}

#[derive(Debug)]
pub enum Problem {
    /// Only this person's address was refused. Others can still work.
    Address(String),
    /// Nothing can be sent right now, such as a wrong password or no connection.
    Server(String),
}

impl Problem {
    pub fn text(&self) -> &str {
        match self { Self::Address(text) | Self::Server(text) => text }
    }
}

/// Emails are compared without upper case, and need a name on both sides of the @.
pub fn clean_email(value: &str) -> Result<String> {
    let address = input::email(value)?.to_lowercase();
    if address.parse::<lettre::Address>().is_ok() { Ok(address) } else { Err(AppError::invalid("Enter a valid email address")) }
}

impl Mailer {
    /// None when no mail server is set.
    pub fn new(config: &Config) -> std::result::Result<Option<Self>, String> {
        let mail = &config.mail;
        if mail.server.is_empty() {
            return Ok(None);
        }
        let from = mail.from.parse().map_err(|_| "mail.from must look like \"Your Company <hello@example.com>\"")?;
        let tls = || TlsParameters::new(mail.server.clone()).map_err(|e| format!("mail.server: {e}"));
        let security = match mail.security {
            Security::Starttls => Tls::Required(tls()?),
            Security::Tls => Tls::Wrapper(tls()?),
            Security::None => Tls::None,
        };
        // The name of the site, not of this computer, which can be private.
        let host = config.server.site.split_once("://").map_or("localhost", |(_, host)| host.split(':').next().unwrap_or(host));
        let mut server = AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&mail.server)
            .port(mail.port).tls(security).timeout(Some(Duration::from_secs(30)))
            .hello_name(ClientId::Domain(host.to_owned()));
        if !mail.user.is_empty() {
            let password = std::env::var("MAIL_PASSWORD").map_err(|_| "mail.user is set, so the environment variable MAIL_PASSWORD is needed too")?;
            server = server.credentials(Credentials::new(mail.user.clone(), password));
        }
        Ok(Some(Self { server: server.build(), from }))
    }

    pub async fn send(&self, mail: Mail<'_>) -> std::result::Result<(), Problem> {
        let address = mail.to.parse().map_err(|_| Problem::Address("Not a valid address".into()))?;
        let name = Some(mail.name.to_owned()).filter(|n| !n.is_empty());
        let mut message = Message::builder().from(self.from.clone()).to(Mailbox::new(name, address)).subject(mail.subject);
        if let Some(leave) = mail.leave {
            for (name, value) in [("List-Unsubscribe", format!("<{leave}>")), ("List-Unsubscribe-Post", "List-Unsubscribe=One-Click".into())] {
                message = message.raw_header(HeaderValue::new(HeaderName::new_from_ascii_str(name), value));
            }
        }
        let message = message.multipart(MultiPart::alternative_plain_html(mail.text, mail.html)).map_err(|e| Problem::Address(e.to_string()))?;
        match self.server.send(message).await {
            Ok(_) => Ok(()),
            Err(e) => {
                // 550 to 554 are about this message or address. Everything else would hit the next one too.
                let about_address = e.status().is_some_and(|code| (550..=554).contains(&u16::from(code)));
                let text: String = e.to_string().chars().take(300).collect();
                Err(if about_address { Problem::Address(text) } else { Problem::Server(text) })
            }
        }
    }
}

/// A mail server for tests.
#[cfg(test)]
pub mod fake {
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};

    pub type Inbox = Arc<Mutex<Vec<(String, String)>>>;

    /// A mail server that keeps what it gets. It refuses "refused…" and is out of order for "broken…".
    pub async fn mail_server() -> (u16, Inbox) {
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
}
