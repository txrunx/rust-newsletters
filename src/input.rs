//! Form parts and checks for what people type, shared by the apps.

use crate::error::{AppError, Result};
use maud::{html, Markup};

/// Trims a text and refuses one that is too long.
pub fn text(value: &str, label: &str, max: usize) -> Result<String> {
    // Browsers send line breaks as \r\n.
    let value = value.replace("\r\n", "\n").trim().to_owned();
    if value.chars().count() > max {
        return Err(AppError::invalid(format!("{label} must be at most {max} characters")));
    }
    Ok(value)
}

/// Like `text`, but it can't be empty.
pub fn required(value: &str, label: &str, max: usize) -> Result<String> {
    let value = text(value, label, max)?;
    if value.is_empty() { Err(AppError::invalid(format!("{label} can't be empty"))) } else { Ok(value) }
}

pub fn email(value: &str) -> Result<String> {
    let value = text(value, "Email", 200)?;
    if value.is_empty() || value.contains('@') { Ok(value) } else { Err(AppError::invalid("Enter a valid email address")) }
}

pub fn search_box(label: &str, value: &str) -> Markup {
    html! { form class="row between" role="search" {
        input class="grow" type="search" name="q" value=(value) placeholder=(label) aria-label=(label);
        button class="btn" { "Search" }
    } }
}

