use std::{collections::BTreeSet, fmt::Write as _};

use serenity::{
    builder::{CreateCommand, CreateCommandOption},
    model::application::CommandOptionType,
};

use crate::config::MAX_VOLUME_PERCENT;

/// Every command Auxide registers.
///
/// Which members of a server may run which of these is deliberately not decided
/// here. Discord already has a per-command permission editor, an audit log, and
/// somewhere for a server's own administrators to reach both — so these are
/// registered open, and narrowing them is something a server does to itself
/// without anybody touching a file on the host.
///
/// The one restriction applied to all of them is that they are useless outside
/// a server. Auxide has a queue, a voice channel, and a room per server; a
/// direct message has none of those, so a command offered there could only ever
/// be refused.
pub(super) fn command_definitions() -> Vec<CreateCommand> {
    playing_commands()
        .into_iter()
        .chain(queue_commands())
        .chain([
            CreateCommand::new("help").description("What Auxide can do, and who sees each answer")
        ])
        .map(|command| command.dm_permission(false))
        .collect()
}

/// Retired commands can remain cached by Discord after an upgrade.
pub(super) const RETIRED_COMMANDS: [&str; 4] = ["seek", "forward", "rewind", "restart"];

/// How `/help` groups commands, by name.
///
/// Only the grouping lives here; every description is read back from the
/// command as it will be registered. A command missing from this table still
/// appears in help under the last heading, so adding one can leave it in the
/// wrong place but never make it disappear.
const HELP_GROUPS: [(&str, &[&str]); 4] = [
    (
        "Playing",
        &[
            "play",
            "play-next",
            "now-playing",
            "skip",
            "pause",
            "resume",
            "volume",
        ],
    ),
    (
        "The queue",
        &[
            "queue",
            "clear",
            "remove",
            "move",
            "fairqueue",
            "shuffle",
            "repeat",
            "history",
            "export",
            "import",
        ],
    ),
    ("The voice channel", &["join", "leave", "stop"]),
    ("About Auxide", &["help"]),
];

/// Reads back a command's name and description as it will be registered.
///
/// Serenity keeps a builder's fields private, so the payload it produces is the
/// only place to read them from. Going through that rather than keeping a
/// second list of descriptions is what stops help from ever describing a
/// command that is not there, or wording one differently from Discord's own
/// command picker.
fn described(command: &CreateCommand) -> Option<(String, String)> {
    let payload = serde_json::to_value(command).ok()?;
    let name = payload.get("name")?.as_str()?.to_owned();
    let description = payload.get("description")?.as_str()?.to_owned();
    Some((name, description))
}

/// Renders every registered command, grouped, plus the rules worth knowing.
pub(super) fn help_text() -> String {
    let commands = command_definitions();
    let described = commands.iter().filter_map(described).collect::<Vec<_>>();
    let mut listed = BTreeSet::new();
    let mut text = String::new();

    for (heading, names) in HELP_GROUPS {
        let mut group = String::new();
        for name in names {
            if let Some((name, description)) =
                described.iter().find(|(candidate, _)| candidate == name)
            {
                listed.insert(name.clone());
                let _ = writeln!(group, "`/{name}` — {description}");
            }
        }
        if !group.is_empty() {
            let _ = write!(text, "**{heading}**\n{group}\n");
        }
    }
    // A command nobody thought to group is still a command somebody can run.
    for (name, description) in described.iter().filter(|(name, _)| !listed.contains(name)) {
        let _ = writeln!(text, "`/{name}` — {description}");
    }

    text.push_str(
        "**Worth knowing**\n\
         Search results and refusals reach only you; what you queued, skipped, or stopped \
         reaches the channel.\n\
         An empty queue is not a departure — Auxide waits, and every track that plays resets \
         that wait.\n\
         Skipping somebody else's track needs half the channel to agree. Your own never does.",
    );
    text
}

fn skip_duplicates() -> CreateCommandOption {
    CreateCommandOption::new(
        CommandOptionType::Boolean,
        "skip-duplicates",
        "Skip repeated videos when adding a playlist or queue file",
    )
}

fn query_option() -> CreateCommandOption {
    CreateCommandOption::new(
        CommandOptionType::String,
        "query",
        "YouTube URL or search terms",
    )
    .required(true)
    .set_autocomplete(true)
    .min_length(1)
    .max_length(200)
}

/// Commands about what is playing now.
fn playing_commands() -> Vec<CreateCommand> {
    vec![
        CreateCommand::new("play")
            .description("Queue a YouTube URL or search")
            .add_option(query_option())
            .add_option(skip_duplicates()),
        CreateCommand::new("play-next")
            .description("Queue one video or search result directly after this track")
            .add_option(query_option()),
        CreateCommand::new("queue")
            .description("Show the current queue")
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::Integer,
                    "page",
                    "Which page of waiting tracks to show",
                )
                .required(false)
                .min_int_value(1),
            ),
        CreateCommand::new("clear").description("Drop everything waiting, and keep playing"),
        CreateCommand::new("move")
            .description("Move a waiting track to another position in /queue")
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::Integer,
                    "from",
                    "Current waiting position",
                )
                .required(true)
                .min_int_value(1),
            )
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::Integer,
                    "to",
                    "Final waiting position",
                )
                .required(true)
                .min_int_value(1),
            ),
        CreateCommand::new("remove")
            .description("Take one waiting track out of the queue")
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::Integer,
                    "position",
                    "Its number in /queue",
                )
                .required(true)
                .min_int_value(1),
            ),
        CreateCommand::new("skip")
            .description("Skip the current track, or take waiting ones out")
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::String,
                    "tracks",
                    "A waiting position or run of them, like 3 or 3-7",
                )
                .required(false)
                .min_length(1)
                .max_length(16),
            )
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::User,
                    "requester",
                    "Take out everything this person queued",
                )
                .required(false),
            ),
    ]
}

fn stop_command() -> CreateCommand {
    CreateCommand::new("stop")
        .description("Clear the queue and disconnect now, or choose one scheduling option")
        .add_option(
            CreateCommandOption::new(
                CommandOptionType::String,
                "after",
                "Stop when this track finishes, fails, or is skipped",
            )
            .add_string_choice("Current track", "current"),
        )
        .add_option(
            CreateCommandOption::new(
                CommandOptionType::Integer,
                "minutes",
                "Stop in this many minutes, including time paused",
            )
            .min_int_value(1)
            .max_int_value(1440),
        )
        .add_option(CreateCommandOption::new(
            CommandOptionType::Boolean,
            "cancel",
            "Choose True to cancel the scheduled stop",
        ))
}

/// Commands about the queue behind it.
fn queue_commands() -> Vec<CreateCommand> {
    vec![
        CreateCommand::new("history")
            .description("Show what has already played, or queue one of them again")
            .add_option(
                CreateCommandOption::new(CommandOptionType::Integer, "page", "Which page to show")
                    .required(false)
                    .min_int_value(1),
            )
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::Integer,
                    "replay",
                    "Queue this one again, by its number",
                )
                .required(false)
                .min_int_value(1),
            ),
        CreateCommand::new("export").description("Save the queue to a file you can bring back"),
        CreateCommand::new("import")
            .description("Queue everything in a file /export made")
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::Attachment,
                    "file",
                    "A file /export made",
                )
                .required(true),
            )
            .add_option(skip_duplicates()),
        CreateCommand::new("join")
            .description("Come into your voice channel, and pick up any queue"),
        CreateCommand::new("leave").description("Leave the voice channel, and keep the queue"),
        stop_command(),
        CreateCommand::new("fairqueue")
            .description("Let listeners take turns with their waiting tracks")
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::String,
                    "mode",
                    "Take turns or keep the displayed order",
                )
                .required(true)
                .add_string_choice("on", "on")
                .add_string_choice("off", "off"),
            ),
        CreateCommand::new("shuffle")
            .description("Play the queue in random order, or reorder it once")
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::String,
                    "mode",
                    "Omit to turn shuffle on or off",
                )
                .required(false)
                .add_string_choice("on", "on")
                .add_string_choice("off", "off")
                .add_string_choice("once", "once"),
            ),
        CreateCommand::new("repeat")
            .description("Choose what happens when a track ends")
            .add_option(
                CreateCommandOption::new(CommandOptionType::String, "mode", "What to repeat")
                    .required(true)
                    .add_string_choice("off", "off")
                    .add_string_choice("single", "single")
                    .add_string_choice("all", "all"),
            ),
        CreateCommand::new("now-playing").description("Show the current track"),
        CreateCommand::new("pause").description("Hold the current track where it is"),
        CreateCommand::new("resume").description("Continue a held track"),
        CreateCommand::new("volume")
            .description("Show or set how loud Auxide plays")
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::Integer,
                    "level",
                    "Percent of the source's own level; omit to show the current one",
                )
                .required(false)
                .min_int_value(1)
                .max_int_value(u64::from(MAX_VOLUME_PERCENT)),
            ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    use super::super::{EMBED_DESCRIPTION_CHARS, bounded_embed};

    #[test]
    fn every_command_is_offered_only_inside_a_server() {
        // Auxide has a queue, a voice channel, and a room per server. A command
        // offered in a direct message could only ever be refused, so none of
        // them should be offered there — and a command added later must not be
        // able to slip through without this.
        for command in command_definitions() {
            let payload = serde_json::to_value(&command).expect("a command serialises");
            let name = payload["name"].as_str().unwrap_or_default().to_owned();
            assert_eq!(
                payload
                    .get("dm_permission")
                    .and_then(serde_json::Value::as_bool),
                Some(false),
                "/{name} is offered in direct messages"
            );
        }
    }

    #[test]
    fn nothing_is_narrowed_before_a_server_has_narrowed_it() {
        // Deciding here who may run what would take the decision away from the
        // server administrators who have Discord's editor, its audit log, and
        // the context to use both.
        for command in command_definitions() {
            let payload = serde_json::to_value(&command).expect("a command serialises");
            let name = payload["name"].as_str().unwrap_or_default().to_owned();
            assert!(
                payload.get("default_member_permissions").is_none(),
                "/{name} decides who may run it, instead of leaving that to the server"
            );
        }
    }

    #[test]
    fn help_describes_every_command_that_is_registered() {
        let text = help_text();
        for command in command_definitions() {
            let (name, description) =
                described(&command).expect("a registered command has a name and a description");
            assert!(
                text.contains(&format!("`/{name}` — {description}")),
                "/{name} is registered but missing from help"
            );
        }
        // Including itself, which is the command somebody runs to find the
        // others.
        assert!(text.contains("`/help`"));
    }

    #[test]
    fn a_withdrawn_command_is_offered_nowhere() {
        // Discord's picker, `/help`, and the dispatcher are three different
        // places a command can be visible, and a command that is off has to be
        // off in all of them: one that help still lists is a promise the bot
        // will refuse, and one Discord still offers is the crash it was
        // withdrawn for.
        let text = help_text();
        let registered: Vec<String> = command_definitions()
            .iter()
            .filter_map(described)
            .map(|(name, _)| name)
            .collect();
        for name in RETIRED_COMMANDS {
            assert!(
                !registered.iter().any(|listed| listed == name),
                "/{name} is disabled but still registered"
            );
            assert!(!text.contains(&format!("`/{name}`")), "/{name} is in help");
        }
    }

    #[test]
    fn what_is_still_offered_did_not_go_with_them() {
        // The withdrawal is four commands, not the group they sat in. `/pause`
        // and `/resume` are in the same help heading and are the ones people
        // actually use.
        let registered: Vec<String> = command_definitions()
            .iter()
            .filter_map(described)
            .map(|(name, _)| name)
            .collect();
        for name in [
            "play",
            "pause",
            "resume",
            "skip",
            "now-playing",
            "queue",
            "help",
        ] {
            assert!(
                registered.iter().any(|listed| listed == name),
                "/{name} went missing"
            );
        }
    }

    #[test]
    fn help_stays_inside_what_an_embed_will_hold() {
        assert!(bounded_embed(help_text()).chars().count() <= EMBED_DESCRIPTION_CHARS);
        assert_eq!(
            bounded_embed("x".repeat(EMBED_DESCRIPTION_CHARS + 100))
                .chars()
                .count(),
            EMBED_DESCRIPTION_CHARS
        );
    }

    #[test]
    fn a_command_nobody_grouped_still_appears() {
        // Every name in the grouping table has to be a command that exists, or
        // the heading it sits under is describing something imaginary.
        let registered = command_definitions()
            .iter()
            .filter_map(described)
            .map(|(name, _)| name)
            .collect::<BTreeSet<_>>();
        for (heading, names) in HELP_GROUPS {
            for name in names {
                assert!(
                    registered.contains(*name),
                    "help groups /{name} under {heading}, but nothing registers it"
                );
            }
        }
    }
}
