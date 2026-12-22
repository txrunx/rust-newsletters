//! Sends email through the mail server in `client.toml`.

use crate::config::{Config, Security};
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

impl Mailer {
    /// None when no mail server is set.
    pub fn new(config: &Config) -> Result<Option<Self>, String> {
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

    pub async fn send(&self, mail: Mail<'_>) -> Result<(), Problem> {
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
