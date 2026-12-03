use anyhow::{Context, Result, anyhow, bail};
use unicode_width::UnicodeWidthStr;

use crate::{
    pikpak::{EVENTS_PAGE_SIZE, EventsResponse, FileInfoResponse, PikPak},
    theme::{self, FileCategory},
};

fn player_hook(args: &[String]) -> Result<()> {
    // Hooks must use the saved session. Interactive CLI sign-in could replace it
    // using a different account's configured credentials before checking owner.
    let client = PikPak::new()?;
    match args {
        [cmd] if cmd == "owner" => println!("{}", client.playback_owner()?),
        [cmd, id, flag, owner] if cmd == "progress" && flag == "--owner" => {
            let progress = client.playback_progress(owner, id)?;
            println!("{}", serde_json::to_string(&progress)?);
        }
        [cmd, id, position, duration, flag, owner] if cmd == "report" && flag == "--owner" => {
            client.report_playback(
                owner,
                id,
                position.parse().context("invalid POSITION_MS")?,
                duration.parse().context("invalid DURATION_MS")?,
            )?;
            println!("true");
        }
        _ => bail!(
            "Use events owner, events progress FILE_ID --owner OWNER, or events report FILE_ID POSITION_MS DURATION_MS --owner OWNER"
        ),
    }
    Ok(())
}

const DEFAULT_LIMIT: u32 = 20;

const FILE_CATEGORIES: &[(&str, FileCategory)] = &[
    ("archive", FileCategory::Archive),
    ("image", FileCategory::Image),
    ("video", FileCategory::Video),
    ("audio", FileCategory::Audio),
    ("document", FileCategory::Document),
    ("code", FileCategory::Code),
    ("other", FileCategory::Default),
];

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum LatestFileFilter {
    Any,
    Category(FileCategory),
}

impl LatestFileFilter {
    pub(super) fn parse(value: &str) -> Result<Self> {
        if value.eq_ignore_ascii_case("any") {
            return Ok(Self::Any);
        }
        FILE_CATEGORIES
            .iter()
            .find(|(name, _)| value.eq_ignore_ascii_case(name))
            .map(|&(_, category)| Self::Category(category))
            .ok_or_else(|| {
                let choices = FILE_CATEGORIES
                    .iter()
                    .map(|(name, _)| *name)
                    .collect::<Vec<_>>()
                    .join(", ");
                anyhow!("unknown --latest category '{value}'; choose any or one of: {choices}")
            })
    }

    fn accepts(self, category: FileCategory) -> bool {
        self == Self::Any || self == Self::Category(category)
    }
}

pub(super) fn latest_file(
    client: &PikPak,
    filter: LatestFileFilter,
) -> Result<(String, FileInfoResponse)> {
    let page = client.events_page(EVENTS_PAGE_SIZE, false, None)?;
    for (id, category) in recent_additions(&page) {
        if category.is_some_and(|category| !filter.accepts(category)) {
            continue;
        }
        let info = client.file_info(id)?;
        // Some events omit the resource kind or filename.
        if info.kind.as_deref() == Some("drive#folder") {
            continue;
        }
        let category =
            category.or_else(|| classify(Some(&info.name), info.mime_type.as_deref().into_iter()));
        if filter.accepts(category.unwrap_or(FileCategory::Default)) {
            return Ok((id.to_owned(), info));
        }
    }

    let kind = match filter {
        LatestFileFilter::Any => "file",
        LatestFileFilter::Category(category) => FILE_CATEGORIES
            .iter()
            .find_map(|&(name, candidate)| (candidate == category).then_some(name))
            .unwrap_or("file"),
    };
    Err(anyhow!(
        "no recently added {kind} found in the first {EVENTS_PAGE_SIZE} events"
    ))
}

fn classify<'a>(
    name: Option<&str>,
    mut mime_types: impl Iterator<Item = &'a str>,
) -> Option<FileCategory> {
    if mime_types.any(|mime| mime.starts_with("video/")) {
        Some(FileCategory::Video)
    } else {
        name.filter(|name| !name.is_empty())
            .map(theme::categorize_name)
    }
}

fn recent_additions(
    response: &EventsResponse,
) -> impl Iterator<Item = (&str, Option<FileCategory>)> {
    // The events API is newest first. Skip activity that did not add files.
    response
        .events
        .iter()
        .take(EVENTS_PAGE_SIZE as usize)
        .filter_map(|event| {
            if !matches!(
                event.event_type.as_deref()?.to_ascii_uppercase().as_str(),
                "TYPE_UPLOAD"
                    | "TYPE_RESTORE"
                    | "TYPE_CREATE"
                    | "TYPE_COPY"
                    | "FILE_CREATED"
                    | "FILE_UPLOADED"
                    | "FILE_RESTORED"
                    | "FILE_COPIED"
            ) {
                return None;
            }
            let resource = event.reference_resource.as_ref();
            if resource.and_then(|resource| resource.kind.as_deref()) == Some("drive#folder") {
                return None;
            }
            let id = resource
                .and_then(|resource| resource.id.as_deref())
                .filter(|id| !id.is_empty())
                .or_else(|| event.file_id.as_deref().filter(|id| !id.is_empty()))?;
            let name = resource
                .and_then(|resource| resource.name.as_deref())
                .filter(|name| !name.is_empty())
                .or(event.file_name.as_deref());
            let mime_types = resource
                .and_then(|resource| resource.mime_type.as_deref())
                .into_iter()
                .chain(event.mime_type.as_deref());
            Some((id, classify(name, mime_types)))
        })
}

pub fn run(args: &[String]) -> Result<()> {
    if matches!(
        args.first().map(String::as_str),
        Some("owner" | "progress" | "report")
    ) {
        return player_hook(args);
    }
    let client = super::cli_client()?;
    let config = super::cli_config();
    let nerd_font = config.cli_nerd_font;

    let mut playback = false;
    let mut json = false;
    let mut limit = DEFAULT_LIMIT;

    for arg in args {
        match arg.as_str() {
            "--play" => playback = true,
            "-J" | "--json" => json = true,
            other => {
                limit = other.parse::<u32>().map_err(|_| {
                    anyhow::anyhow!(
                        "unknown events argument: {other}\nUsage: pikpaktui events [-J] [limit]"
                    )
                })?;
            }
        }
    }

    let spinner = super::Spinner::new("Fetching events...");
    let resp = if playback {
        client.with_player_owner(|| client.list_events(limit, true))?
    } else {
        client.events(limit)?
    };
    drop(spinner);

    if json {
        let out = serde_json::to_string_pretty(&resp.events).unwrap_or_else(|_| "[]".into());
        println!("{}", out);
        return Ok(());
    }

    if resp.events.is_empty() {
        println!("No recent events");
        return Ok(());
    }

    struct Row {
        event: String,
        event_color: &'static str,
        name: String,
        kind_icon: &'static str,
        date: String,
    }

    let rows: Vec<Row> = resp
        .events
        .iter()
        .map(|ev| {
            // API returns "TYPE_RESTORE", "TYPE_DELETE", etc. — use type_name for display
            let raw_type = ev.event_type.as_deref().unwrap_or("");
            let display = ev.type_name.as_deref().unwrap_or(raw_type);
            let event = if display.is_empty() {
                raw_type.to_string()
            } else {
                display.to_string()
            };
            let event_color = match raw_type {
                t if t.contains("CREATE") || t.contains("UPLOAD") || t.contains("RESTORE") => "32",
                t if t.contains("DELETE") || t.contains("TRASH") => "31",
                t if t.contains("RENAME") || t.contains("MOVE") || t.contains("COPY") => "33",
                _ => "33",
            };
            let (name, time) = if playback {
                (ev.playback_name().unwrap_or("?"), ev.playback_updated_at())
            } else {
                (ev.display_name(), ev.created_time.as_deref())
            };
            let mut name = name.to_owned();
            if playback && let Some(position) = ev.playback_position() {
                name.push_str(&format!("  [{position}]"));
            }
            let is_folder = ev
                .reference_resource
                .as_ref()
                .and_then(|r| r.kind.as_deref())
                .is_some_and(|k| k.contains("folder"));
            let kind_icon = if is_folder {
                if nerd_font { "\u{f07b} " } else { "[D]" }
            } else if nerd_font {
                "\u{f15b} "
            } else {
                "[F]"
            };
            let date = super::format_date(time.unwrap_or(""));
            Row {
                event,
                event_color,
                name,
                kind_icon,
                date,
            }
        })
        .collect();

    // Display width, not bytes: a localized event name would skew the column.
    let w_event = rows
        .iter()
        .map(|r| UnicodeWidthStr::width(r.event.as_str()))
        .max()
        .unwrap_or(5)
        .max(5);
    let w_icon = rows
        .iter()
        .map(|r| UnicodeWidthStr::width(r.kind_icon))
        .max()
        .unwrap_or(3)
        .max(3);
    let w_name = rows
        .iter()
        .map(|r| UnicodeWidthStr::width(r.name.as_str()))
        .max()
        .unwrap_or(4)
        .max(4);
    let w_date = rows.iter().map(|r| r.date.len()).max().unwrap_or(7).max(7);

    let term_width = crossterm::terminal::size()
        .map(|(w, _)| w as usize)
        .unwrap_or(120);
    let fixed = w_event + 2 + w_icon + 2 + w_date + 8;
    let w_name = w_name.min(term_width.saturating_sub(fixed).max(12));

    println!(
        "\x1b[2m{:<w_event$}  {:<w_icon$}  {:<w_name$}  TIME\x1b[0m",
        "EVENT", "", "NAME",
    );

    for r in &rows {
        let name = super::truncate(&r.name, w_name);
        println!(
            "\x1b[{ec}m{event:<w_event$}\x1b[0m  {icon:<w_icon$}  {name:<w_name$}  {date}",
            ec = r.event_color,
            event = r.event,
            icon = r.kind_icon,
            name = name,
            date = r.date,
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_additions_skip_folders_and_return_file_ids_in_event_order() {
        let events = serde_json::from_value::<EventsResponse>(serde_json::json!({"events":[
            {"type":"TYPE_PLAY","file_id":"played","file_name":"played.mp4"},
            {"type":"TYPE_DELETE","file_id":"deleted","file_name":"deleted.mp4"},
            {"type":"TYPE_RENAME","file_id":"renamed","file_name":"renamed.mp4"},
            {"type":"TYPE_UPLOAD","reference_resource":{"id":"folder","kind":"drive#folder","name":"folder.mp4"}},
            {"type":"TYPE_UPLOAD","file_id":"document","file_name":"document.pdf"},
            {"type":"TYPE_RESTORE","id":"event-id","file_id":"file-id","file_name":"old name.mkv",
             "reference_resource":{"id":"file-id","name":"actual name","mime_type":"video/mp4"}},
            {"type":"TYPE_UPLOAD","file_id":"older","file_name":"older.mp4"}
        ]})).unwrap();
        assert_eq!(
            recent_additions(&events).collect::<Vec<_>>(),
            vec![
                ("document", Some(FileCategory::Document)),
                ("file-id", Some(FileCategory::Video)),
                ("older", Some(FileCategory::Video)),
            ]
        );
    }

    #[test]
    fn latest_handles_missing_resource_metadata_and_empty_pages() {
        for event in [
            serde_json::json!({"type":"TYPE_UPLOAD","file_id":"id","file_name":"FILM.MKV"}),
            serde_json::json!({"type":"TYPE_UPLOAD","file_id":"id","file_name":"film","mime_type":"video/mp4"}),
            serde_json::json!({"type":"TYPE_UPLOAD","file_id":"id","mime_type":"video/mp4"}),
            serde_json::json!({"type":"file_created","file_id":"id","file_name":"film.mp4","reference_resource":{"id":"","name":""}}),
        ] {
            let events =
                serde_json::from_value::<EventsResponse>(serde_json::json!({"events":[event]}))
                    .unwrap();
            assert_eq!(
                recent_additions(&events).next(),
                Some(("id", Some(FileCategory::Video)))
            );
        }
        for events in [
            serde_json::json!([]),
            serde_json::json!([
                {"type":"TYPE_UPLOAD","id":"only-event-id","file_name":"film.mp4"},
                {"type":"TYPE_UPLOAD","file_id":"document","file_name":"document.pdf"}
            ]),
        ] {
            let events =
                serde_json::from_value::<EventsResponse>(serde_json::json!({"events":events}))
                    .unwrap();
            assert_eq!(
                recent_additions(&events)
                    .find(|(_, category)| *category == Some(FileCategory::Video)),
                None
            );
        }
    }
}
