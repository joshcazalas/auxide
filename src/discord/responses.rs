use serenity::{
    builder::{
        CreateAllowedMentions, CreateInteractionResponseFollowup, CreateInteractionResponseMessage,
    },
    model::application::CommandInteraction,
};
use url::Url;

use super::{bounded_message, integer_option, query_option, volume_option};

/// Who a command's answer is for.
///
/// Auxide is driven by a room, not by one person: what somebody queued or
/// skipped is the room's business, while their half-finished search and the
/// reason a command was refused are not. This is fixed before the interaction is
/// acknowledged because Discord decides an interaction's audience when it is
/// first answered and will not revisit it afterwards.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Audience {
    /// Visible to the whole text channel.
    Channel,
    /// Visible only to the person who ran the command.
    Requester,
}

/// Decides who a command's answer is for, before Discord is told anything.
///
/// Commands that change what the room hears are announced to the room. Ones that
/// only look something up, and a search whose answer is a list of candidates
/// nobody has chosen between yet, stay with the person who ran them.
pub(super) fn command_audience(command: &CommandInteraction) -> Audience {
    // Three commands are told apart by an argument: `/play` by whether its
    // query is a link, and `/volume` and `/history` by whether they were given
    // anything to change with. A page number is not one of those.
    let argument = match command.data.name.as_str() {
        "play" | "play-next" => query_option(command),
        "volume" => volume_option(command).map(|_| "level"),
        "history" => integer_option(command, "replay").map(|_| "replay"),
        _ => None,
    };
    audience_for(&command.data.name, argument)
}

fn audience_for(command: &str, argument: Option<&str>) -> Audience {
    match command {
        // A URL is played outright, so the answer is the track. Search terms
        // are answered with candidates, and the choice announces itself once it
        // is made.
        "play" | "play-next" if argument.is_some_and(|query| Url::parse(query).is_ok()) => {
            Audience::Channel
        }
        // Setting the level changes what the room hears; asking what it is does
        // not.
        "volume" | "history" if argument.is_some() => Audience::Channel,
        // Everything that changes what the room hears answers the room.
        // Queueing a whole file does; asking what already played, or saving it,
        // does not.
        "skip" | "stop" | "fairqueue" | "shuffle" | "repeat" | "pause" | "resume" | "clear"
        | "remove" | "move" | "import" | "join" | "leave" => Audience::Channel,
        _ => Audience::Requester,
    }
}

pub(super) fn no_mentions() -> CreateAllowedMentions {
    CreateAllowedMentions::new()
        .everyone(false)
        .all_roles(false)
        .all_users(false)
        .replied_user(false)
}

pub(super) fn response_message(content: impl Into<String>) -> CreateInteractionResponseMessage {
    CreateInteractionResponseMessage::new()
        .content(bounded_message(content.into()))
        .ephemeral(true)
        .allowed_mentions(no_mentions())
}

pub(super) fn update_message(content: impl Into<String>) -> CreateInteractionResponseMessage {
    CreateInteractionResponseMessage::new()
        .content(bounded_message(content.into()))
        .allowed_mentions(no_mentions())
}

/// Builds a follow-up message, which is channel-visible unless made ephemeral.
///
/// Follow-ups travel on the interaction's own token, so they reach the channel
/// without Auxide holding permission to post there of its own accord.
pub(super) fn followup_message(content: impl Into<String>) -> CreateInteractionResponseFollowup {
    CreateInteractionResponseFollowup::new()
        .content(bounded_message(content.into()))
        .allowed_mentions(no_mentions())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_room_facing_commands_answer_the_room() {
        assert_eq!(
            audience_for("play", Some("https://www.youtube.com/watch?v=id")),
            Audience::Channel
        );
        // The picker has to stay private, or every search would paste five
        // candidates into the channel and only one of them gets played.
        assert_eq!(
            audience_for("play", Some("artist and track")),
            Audience::Requester
        );
        assert_eq!(audience_for("play-next", Some("song")), Audience::Requester);
        assert_eq!(
            audience_for("play-next", Some("https://youtu.be/abcdefghijk")),
            Audience::Channel
        );
        assert_eq!(audience_for("skip", None), Audience::Channel);
        assert_eq!(audience_for("stop", None), Audience::Channel);
        assert_eq!(audience_for("move", None), Audience::Channel);
        assert_eq!(audience_for("fairqueue", None), Audience::Channel);
        assert_eq!(audience_for("shuffle", None), Audience::Channel);
        assert_eq!(audience_for("pause", None), Audience::Channel);
        assert_eq!(audience_for("resume", None), Audience::Channel);
        // Setting the level changes what everyone hears; asking what it is only
        // answers the person who asked.
        assert_eq!(audience_for("volume", Some("30")), Audience::Channel);
        assert_eq!(audience_for("volume", None), Audience::Requester);
        assert_eq!(audience_for("queue", None), Audience::Requester);
        assert_eq!(audience_for("now-playing", None), Audience::Requester);
    }
}
