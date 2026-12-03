use anyhow::{Result, anyhow};

use crate::{
    config::TuiConfig,
    pikpak::PlayOption,
    player::{self, PlayContext},
    theme::FileCategory,
};

const USAGE: &str = concat!(
    "Usage: pikpaktui play [-l|--list-qualities] <path> [quality]\n",
    "       pikpaktui play --latest [-l|--list-qualities] [quality]\n\n",
    "quality: original, a stream name/resolution like 1080p, or a stream index\n",
    "Omit quality to use the saved TUI playback preference.\n",
    "--list-qualities lists streams without launching a player\n",
    "--latest selects the newest added video in the first 100 events",
);

#[derive(Debug, PartialEq, Eq)]
enum Target {
    Path(String),
    Latest,
}

#[derive(Debug, PartialEq, Eq)]
struct Args {
    target: Target,
    quality: Option<String>,
    list_qualities: bool,
}

fn parse_args(args: &[String]) -> Result<Args> {
    let mut latest = false;
    let mut list_qualities = false;
    let mut positional = Vec::new();
    let mut options = true;
    for arg in args {
        match arg.as_str() {
            "--" if options => options = false,
            "--latest" if options => latest = true,
            "-l" | "--list-qualities" if options => list_qualities = true,
            value if options && value.starts_with('-') => {
                return Err(anyhow!("unknown play option: {value}\n{USAGE}"));
            }
            _ => positional.push(arg.clone()),
        }
    }

    let (target, quality) = match (latest, positional.as_slice()) {
        (false, [path]) => (Target::Path(path.clone()), None),
        (false, [path, quality]) => (Target::Path(path.clone()), Some(quality.clone())),
        (true, []) => (Target::Latest, None),
        (true, [quality]) if !quality.contains(['/', '\\']) => {
            (Target::Latest, Some(quality.clone()))
        }
        _ => return Err(anyhow!("{USAGE}")),
    };
    if list_qualities && quality.is_some() {
        return Err(anyhow!(
            "--list-qualities cannot be combined with a quality selection\n{USAGE}"
        ));
    }
    Ok(Args {
        target,
        quality,
        list_qualities,
    })
}

pub fn run(args: &[String]) -> Result<()> {
    let args = parse_args(args)?;
    let config = super::cli_config();
    if !args.list_qualities && config.player.is_none() {
        return Err(anyhow!(
            "no player configured.\n\
             Set `player` in config.toml at the top level, e.g.:\n\n  \
             player = \"mpv\""
        ));
    }
    let client = super::cli_client()?;
    let mut subtitle_ids = Vec::new();
    let (mut context, info) = match &args.target {
        Target::Path(path) => {
            let (parent_path, name) = super::split_parent_name(path)?;
            let parent_id = client.resolve_path(&parent_path)?;
            let entry = super::find_entry(&client, &parent_id, &name)?;
            if !args.list_qualities && player::needs_subtitles(&config.player_args) {
                // find_entry has already populated this parent folder's cache.
                subtitle_ids =
                    player::matching_subtitle_ids(&entry.name, &client.ls_cached(&parent_id)?);
            }
            (
                playback_context(&parent_path, &entry.name, &entry.id),
                client.player_file_info(&entry.id)?,
            )
        }
        Target::Latest => {
            let (id, info) = client.with_player_owner(|| {
                super::events::latest_file(
                    &client,
                    super::events::LatestFileFilter::Category(FileCategory::Video),
                )
            })?;
            let context = PlayContext {
                name: info.name.clone(),
                path: String::new(),
                id,
                owner: None,
                subtitle_urls: Vec::new(),
            };
            (context, info)
        }
    };
    let options = info.play_options();
    context.owner = client.player_owner().map(str::to_owned);
    if options.is_empty() {
        return Err(anyhow!("no playable streams found for '{}'", context.name));
    }

    if args.list_qualities {
        println!("Available qualities for '{}':", context.name);
        for (i, opt) in options.iter().enumerate() {
            let status = opt
                .unavailable_reason
                .map(|r| format!(" ({r})"))
                .unwrap_or_default();
            println!("  {}. {}{}", i + 1, opt.display_label(), status);
        }
        return Ok(());
    }

    let option = match args.quality.as_deref() {
        Some(quality) => select_quality(&options, quality)?,
        None => {
            let index = PlayOption::preferred_index(&options, config.playback_quality.height())
                .ok_or_else(|| anyhow!(
                    "no available streams for '{}'; use --list-qualities to inspect restrictions",
                    context.name
                ))?;
            &options[index]
        }
    };
    context.subtitle_urls = player::resolve_subtitle_urls(&client, &subtitle_ids);
    launch_player(&config, &option.url, &option.label, &context)
}

fn select_quality<'a>(options: &'a [PlayOption], quality: &str) -> Result<&'a PlayOption> {
    if quality.parse::<usize>() == Ok(0) {
        return Err(anyhow!(
            "stream indices start at 1; use --list-qualities to inspect streams"
        ));
    }
    let quality_lower = quality.to_ascii_lowercase();
    let indexed = quality
        .parse::<usize>()
        .ok()
        .and_then(|index| index.checked_sub(1).and_then(|index| options.get(index)));
    let option = if let Some(option) = indexed {
        option
    } else {
        let height = if quality_lower == "4k" {
            Some(2160)
        } else {
            quality_lower
                .strip_suffix('p')
                .unwrap_or(&quality_lower)
                .parse::<u32>()
                .ok()
                .filter(|height| *height > 0)
        };
        let matched: Vec<_> = options
            .iter()
            .filter(|option| {
                if quality_lower == "original" {
                    option.is_original
                } else {
                    !quality_lower.is_empty()
                        && (option.label.to_ascii_lowercase().contains(&quality_lower)
                            || (!option.is_original && height.is_some() && option.height == height))
                }
            })
            .collect();
        match matched.as_slice() {
            [option] => *option,
            [] => {
                let available: Vec<_> =
                    options.iter().map(|option| option.label.as_str()).collect();
                return Err(anyhow!(
                    "no stream matching '{}'\nAvailable: {}\nUse --list-qualities to inspect streams.",
                    quality,
                    available.join(", ")
                ));
            }
            _ => {
                let names: Vec<_> = matched.iter().map(|option| option.label.as_str()).collect();
                return Err(anyhow!(
                    "'{}' matches multiple streams: {}\nBe more specific or use a stream index.",
                    quality,
                    names.join(", ")
                ));
            }
        }
    };

    if !option.available {
        return Err(anyhow!(
            "stream '{}' is not available: {}",
            option.label,
            option.unavailable_reason.unwrap_or("unavailable")
        ));
    }
    Ok(option)
}

fn playback_context(parent_path: &str, name: &str, id: &str) -> PlayContext {
    let mut components: Vec<&str> = parent_path
        .trim()
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    components.push(name);
    PlayContext {
        name: name.into(),
        path: format!("/{}", components.join("/")),
        id: id.into(),
        owner: None,
        subtitle_urls: Vec::new(),
    }
}

pub(crate) fn player_command(
    config: &TuiConfig,
    url: &str,
    context: &PlayContext,
) -> Result<std::process::Command> {
    let player = config
        .player
        .as_deref()
        .ok_or_else(|| anyhow!("no player configured"))?;
    player::build_command(player, &config.player_args, url, context)
}

fn launch_player(config: &TuiConfig, url: &str, label: &str, context: &PlayContext) -> Result<()> {
    let mut command = player_command(config, url, context)?;
    let program = command.get_program().to_string_lossy().into_owned();
    eprintln!("Playing '{}' ({}) with {}...", context.name, label, program);
    let mut child = command
        .spawn()
        .map_err(|e| anyhow!("failed to launch {}: {}", program, e))?;
    child.wait().map_err(|e| anyhow!("player error: {}", e))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Args> {
        parse_args(&args.iter().map(|arg| (*arg).into()).collect::<Vec<_>>())
    }

    #[test]
    fn parses_default_quality_listing_and_latest_targets() {
        assert_eq!(
            parse(&["/film.mkv"]).unwrap(),
            Args {
                target: Target::Path("/film.mkv".into()),
                quality: None,
                list_qualities: false,
            }
        );
        assert_eq!(
            parse(&["/film.mkv", "1080"]).unwrap().quality.as_deref(),
            Some("1080")
        );
        for args in [
            vec!["-l", "/film.mkv"],
            vec!["/film.mkv", "--list-qualities"],
        ] {
            assert!(parse(&args).unwrap().list_qualities);
        }
        assert_eq!(
            parse(&["--latest"]).unwrap(),
            Args {
                target: Target::Latest,
                quality: None,
                list_qualities: false,
            }
        );
        assert_eq!(
            parse(&["--latest", "720p"]).unwrap().quality.as_deref(),
            Some("720p")
        );
        assert!(parse(&["--latest", "-l"]).unwrap().list_qualities);
        assert_eq!(
            parse(&["--", "--latest"]).unwrap().target,
            Target::Path("--latest".into())
        );
    }

    #[test]
    fn rejects_invalid_arguments_before_loading_a_client() {
        for args in [
            vec![],
            vec!["--list-qualities"],
            vec!["--quality", "1080", "/film.mkv"],
            vec!["--latest", "/film.mkv"],
            vec!["--latest", "1080", "extra"],
            vec!["/film.mkv", "1080", "extra"],
            vec!["-l", "/film.mkv", "1080"],
            vec!["--latest", "-l", "1080"],
        ] {
            assert!(parse(&args).is_err(), "unexpectedly accepted {args:?}");
        }
    }

    fn options() -> Vec<PlayOption> {
        serde_json::from_value::<crate::pikpak::FileInfoResponse>(serde_json::json!({
            "name":"film.mkv", "medias":[
                {"is_origin":true,"link":{"url":"original"},"video":{"height":1080}},
                {"media_name":"Full HD","link":{"url":"1080"},"video":{"height":1080}},
                {"media_name":"720p","link":{"url":"720"}},
                {"media_name":"4K","link":{"url":"4k"},"need_more_quota":true}
            ]
        }))
        .unwrap()
        .play_options()
    }

    #[test]
    fn selects_original_resolution_names_and_one_based_indices() {
        let options = options();
        for quality in ["original", "ORIGINAL", "1"] {
            assert!(select_quality(&options, quality).unwrap().is_original);
        }
        for quality in ["1080", "1080p", "full hd", "2"] {
            assert_eq!(select_quality(&options, quality).unwrap().url, "1080");
        }
        assert_eq!(select_quality(&options, "720").unwrap().url, "720");
        for quality in ["0", "999", "", "4K", "2160p", "4"] {
            assert!(
                select_quality(&options, quality).is_err(),
                "unexpectedly accepted {quality}"
            );
        }
    }

    #[test]
    fn unavailable_or_missing_original_never_silently_plays_a_transcode() {
        let mut options = options();
        options[0].available = false;
        options[0].unavailable_reason = Some("additional playback quota required");
        let error = select_quality(&options, "original")
            .unwrap_err()
            .to_string();
        assert!(error.contains("additional playback quota required"));
        options.remove(0);
        assert!(select_quality(&options, "original").is_err());
        options.push(options[1].clone());
        assert!(
            select_quality(&options, "720")
                .unwrap_err()
                .to_string()
                .contains("multiple streams")
        );
    }

    #[test]
    fn cli_context_matches_resolved_cloud_path_and_stable_id() {
        let context = playback_context(" //TV Shows///Season 1/ ", "--film {id}.mkv", "file-id");
        assert_eq!(context.path, "/TV Shows/Season 1/--film {id}.mkv");
        assert_eq!(context.name, "--film {id}.mkv");
        assert_eq!(context.id, "file-id");
        assert_eq!(playback_context("/", "film.mkv", "id").path, "/film.mkv");
    }
}
