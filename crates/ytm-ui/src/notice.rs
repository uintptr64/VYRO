//! Every message the app shows, and the one queue that decides which.
//!
//! One rule per kind:
//! - success that is already visible on screen says nothing (there is no
//!   [`Notice`] for it);
//! - [`Kind::Quiet`]: a short confirmation, or a failed action, that leaves on
//!   its own;
//! - [`Kind::Attention`]: something really stopped; it stays until solved;
//! - only what cannot be undone asks first, and that is a dialog, not a notice.
//!
//! At most one card is on screen. A new notice of the same kind replaces or
//! counts up the old one.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::action::UiAction;

/// How long a playback problem waits before it is shown.
pub const SETTLE: Duration = Duration::from_secs(2);
/// How long a closed problem is not said again.
pub const COOL_DOWN: Duration = Duration::from_secs(60);
/// A plain confirmation's life.
const CONFIRM_LIFE: Duration = Duration::from_secs(4);
/// A failed action's life.
const FAILED_LIFE: Duration = Duration::from_secs(6);
/// How long Undo is offered.
const UNDO_LIFE: Duration = Duration::from_secs(6);

/// What a notice asks of the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Already visible on screen: never shown.
    Silent,
    /// Short, leaves by itself.
    Quiet,
    /// Stays until the problem is solved or it is closed.
    Attention,
}

/// The user's choice in Settings > General > Notifications.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Level {
    /// Every confirmation too.
    All,
    /// Problems, failed actions, Undo and "Added to playlist".
    #[default]
    Important,
    /// Only a stopped sign-in.
    Off,
}

impl Level {
    /// Reads the stored value (`all`, `important`, `off`).
    pub fn from_setting(value: Option<&str>) -> Self {
        match value {
            Some("all") => Self::All,
            Some("off") => Self::Off,
            _ => Self::Important,
        }
    }
}

/// Which picture goes with a notice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mark {
    /// Done.
    Done,
    /// Something did not work.
    Warning,
}

/// What a card's button does.
#[derive(Debug, Clone, PartialEq)]
pub enum Button {
    /// A contract action.
    Ui(UiAction),
}

/// Every message the app can say. Adding one does not compile until its kind,
/// text and button are chosen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    /// Something that worked and shows on screen by itself: a row left, a
    /// song joined the queue, a state was saved.
    Done(String),
    /// Clear queue, with Undo.
    QueueCleared,
    /// "Not interested" took a song out of the queue.
    NotInterestedRemoved,
    /// "Not interested" on the playing song.
    NotInterestedSkipped,
    /// The dialog closed and nothing else shows the song arrived.
    AddedToPlaylist,
    /// The recommendation data was deleted.
    RecommendationsReset,
    /// Choices were copied from the old app.
    SettingsImported,
    /// The playback stop was lifted.
    PlaybackReset,
    /// The Start menu shortcut was added or removed.
    Shortcut(String),
    /// Something the user asked for did not work.
    Failed(String),
    /// The sign-in ran out.
    SignInExpired,
    /// Google wants the sign-in confirmed.
    ConfirmSignIn,
    /// Likes and playlist changes are off.
    AccountUnconfirmed,
    /// Playback is stopped until the user acts.
    PlaybackStopped(String),
    /// The player itself is gone.
    PlayerUnavailable(String),
    /// The player view hangs.
    Unresponsive,
    /// A song could not be played.
    SongFailed(String),
    /// The song the user picked could not be played. `skipped`: another one plays.
    PickedSongFailed {
        /// Why it failed.
        text: String,
        /// Another song plays since.
        skipped: bool,
    },
    /// The settings file could not be read.
    SettingsUnreadable,
    /// An update is downloaded. Settings shows it; this is for Windows only.
    UpdateReady(String),
}

impl Notice {
    /// The rule this message follows.
    pub fn kind(&self) -> Kind {
        match self {
            Self::Done(_) | Self::UpdateReady(_) => Kind::Silent,
            Self::QueueCleared
            | Self::NotInterestedRemoved
            | Self::NotInterestedSkipped
            | Self::AddedToPlaylist
            | Self::RecommendationsReset
            | Self::SettingsImported
            | Self::PlaybackReset
            | Self::Shortcut(_)
            | Self::Failed(_) => Kind::Quiet,
            Self::SignInExpired
            | Self::ConfirmSignIn
            | Self::AccountUnconfirmed
            | Self::PlaybackStopped(_)
            | Self::PlayerUnavailable(_)
            | Self::Unresponsive
            | Self::SongFailed(_)
            | Self::PickedSongFailed { .. }
            | Self::SettingsUnreadable => Kind::Attention,
        }
    }

    /// The one line of the card. `count` is how often it happened.
    pub fn text(&self, count: u32) -> String {
        match self {
            Self::QueueCleared => "Queue cleared".into(),
            Self::NotInterestedRemoved => "Removed. You'll hear less like this.".into(),
            Self::NotInterestedSkipped => "Skipped. You'll hear less like this.".into(),
            Self::AddedToPlaylist => "Added to playlist".into(),
            Self::RecommendationsReset => "Recommendations were reset".into(),
            Self::SettingsImported => "Settings copied from the old app".into(),
            Self::PlaybackReset => "You can try playing again".into(),
            Self::Done(text)
            | Self::Shortcut(text)
            | Self::Failed(text)
            | Self::PlaybackStopped(text) => text.replace("player backend error: ", ""),
            Self::PlayerUnavailable(reason) => reason.clone(),
            Self::SignInExpired => "Your sign-in expired".into(),
            Self::ConfirmSignIn => "Google wants you to confirm your sign-in".into(),
            Self::AccountUnconfirmed => "Likes and playlists are off: account not confirmed".into(),
            Self::Unresponsive => "YouTube Music isn't responding".into(),
            Self::SongFailed(_) if count > 1 => format!("{count} songs couldn't be played"),
            Self::SongFailed(reason) => reason.clone(),
            Self::PickedSongFailed { text, .. } => text.clone(),
            Self::SettingsUnreadable => "Settings couldn't be read, so defaults are used".into(),
            Self::UpdateReady(version) => format!("Vyro {version} is ready to install"),
        }
    }

    /// The card's one button.
    pub fn action(&self) -> Option<(&'static str, Button)> {
        match self {
            Self::QueueCleared => Some(("Undo", Button::Ui(UiAction::UndoClearQueue))),
            Self::NotInterestedRemoved | Self::NotInterestedSkipped => {
                Some(("Undo", Button::Ui(UiAction::UndoNotInterested)))
            }
            Self::SignInExpired | Self::ConfirmSignIn => Some(("Sign in", Button::Ui(UiAction::OpenSignIn))),
            Self::AccountUnconfirmed => Some(("Retry", Button::Ui(UiAction::RetryAccountVerification))),
            Self::PlaybackStopped(_) => Some(("Settings", Button::Ui(UiAction::OpenSettings))),
            Self::SongFailed(_) | Self::PickedSongFailed { skipped: false, .. } => {
                Some(("Retry", Button::Ui(UiAction::RetryStream)))
            }
            Self::Unresponsive => Some(("Reload", Button::Ui(UiAction::Refresh))),
            Self::Done(_)
            | Self::AddedToPlaylist
            | Self::RecommendationsReset
            | Self::SettingsImported
            | Self::PlaybackReset
            | Self::Shortcut(_)
            | Self::Failed(_)
            | Self::SettingsUnreadable
            // Retry would restart the song playing now.
            | Self::PickedSongFailed { skipped: true, .. }
            | Self::UpdateReady(_)
            // The player bar shows it, with its own retry.
            | Self::PlayerUnavailable(_) => None,
        }
    }

    /// The picture on the card.
    pub fn mark(&self) -> Mark {
        match self {
            Self::QueueCleared
            | Self::NotInterestedRemoved
            | Self::NotInterestedSkipped
            | Self::AddedToPlaylist
            | Self::RecommendationsReset
            | Self::SettingsImported
            | Self::PlaybackReset
            | Self::Shortcut(_)
            | Self::UpdateReady(_) => Mark::Done,
            _ => Mark::Warning,
        }
    }

    /// Whether it is also worth a Windows notification: playback stopped for
    /// good (only said while no window shows), or an update is ready.
    pub fn alerts(&self) -> bool {
        matches!(
            self,
            Self::SignInExpired
                | Self::PlaybackStopped(_)
                | Self::PlayerUnavailable(_)
                | Self::SongFailed(_)
                | Self::PickedSongFailed { .. }
                | Self::UpdateReady(_)
        )
    }

    fn allowed(&self, level: Level) -> bool {
        match level {
            Level::All => true,
            Level::Important => !matches!(
                self,
                Self::RecommendationsReset
                    | Self::SettingsImported
                    | Self::PlaybackReset
                    | Self::Shortcut(_)
            ),
            Level::Off => {
                matches!(self, Self::SignInExpired | Self::ConfirmSignIn | Self::AccountUnconfirmed)
            }
        }
    }

    fn life(&self) -> Duration {
        if self.action().is_some() {
            UNDO_LIFE
        } else if matches!(self, Self::Failed(_)) {
            FAILED_LIFE
        } else {
            CONFIRM_LIFE
        }
    }

    /// Lower shows first among the problems.
    fn rank(&self) -> u8 {
        match self {
            Self::SignInExpired => 0,
            Self::ConfirmSignIn => 1,
            Self::PlaybackStopped(_) => 2,
            Self::PlayerUnavailable(_) => 3,
            Self::Unresponsive => 4,
            Self::SongFailed(_) | Self::PickedSongFailed { .. } => 5,
            Self::AccountUnconfirmed => 6,
            _ => 7,
        }
    }

    /// The same message: every song failure is one, other texts are their own.
    fn key(&self) -> String {
        match self {
            Self::SongFailed(_) => "song".into(),
            Self::PickedSongFailed { .. } => "picked".into(),
            other => format!("{other:?}"),
        }
    }

    /// Whether a playing song means the problem is over.
    fn solved_by_playing(&self) -> bool {
        matches!(self, Self::SongFailed(_) | Self::PlaybackStopped(_))
    }
}

/// The card to draw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Card {
    /// What it says.
    pub notice: Notice,
    /// How often it happened.
    pub count: u32,
}

impl Card {
    /// The one line.
    pub fn text(&self) -> String {
        self.notice.text(self.count)
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Problem {
    notice: Notice,
    count: u32,
    since: Instant,
    shown: bool,
}

/// The one owner of what is said.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NoticeCenter {
    /// The user's setting.
    pub level: Level,
    quiet: Option<(Notice, Instant)>,
    /// Problems reported once: a song that failed, a stop.
    events: Vec<Problem>,
    /// Problems read from the app's state each frame.
    states: Vec<Problem>,
    closed: HashMap<String, Instant>,
    current: Option<Card>,
    held_at: Option<Instant>,
}

impl NoticeCenter {
    /// Takes a notice reported by the app.
    pub fn push(&mut self, notice: Notice, now: Instant) {
        if notice == Notice::PlaybackReset {
            self.events.retain(|p| !matches!(p.notice, Notice::PlaybackStopped(_)));
        }
        match notice {
            Notice::Done(_) | Notice::UpdateReady(_) => {}
            // These come from the app's state; the report is for Windows only.
            Notice::SignInExpired | Notice::PlayerUnavailable(_) => {}
            _ if notice.kind() == Kind::Quiet => {
                let cooling = matches!(notice, Notice::Failed(_)) && self.cooling(&notice, now);
                if notice.allowed(self.level) && !cooling {
                    let until = now + notice.life();
                    self.quiet = Some((notice, until));
                    self.held_at = None;
                }
            }
            Notice::PickedSongFailed { .. } => {
                // A new pick: said again, whatever was closed before.
                let key = notice.key();
                self.closed.remove(&key);
                self.events.retain(|p| p.notice.key() != key);
                self.events.push(Problem { notice, count: 1, since: now, shown: false });
            }
            _ => {
                let key = notice.key();
                match self.events.iter_mut().find(|p| p.notice.key() == key) {
                    Some(problem) => {
                        problem.count += 1;
                        problem.notice = notice;
                        // Still skipping: wait until it settles.
                        if !problem.shown {
                            problem.since = now;
                        }
                    }
                    None => {
                        self.events.push(Problem { notice, count: 1, since: now, shown: false })
                    }
                }
            }
        }
    }

    /// Settles what is on screen. `states` are the problems true right now and
    /// `playing` whether a song plays.
    pub fn update(&mut self, now: Instant, states: &[Notice], playing: bool) -> Option<Card> {
        self.closed
            .retain(|key, at| now < *at + COOL_DOWN || states.iter().any(|s| &s.key() == key));
        self.states.retain(|p| states.contains(&p.notice));
        for state in states {
            if !self.states.iter().any(|p| &p.notice == state) {
                self.states.push(Problem {
                    notice: state.clone(),
                    count: 1,
                    since: now,
                    shown: false,
                });
            }
        }
        for problem in &mut self.events {
            if let Notice::PickedSongFailed { skipped, .. } = &mut problem.notice {
                *skipped |= playing;
            }
        }
        // A skipped pick stays long enough to be read.
        self.events.retain(|p| match &p.notice {
            Notice::PickedSongFailed { skipped, .. } => !(*skipped && now >= p.since + FAILED_LIFE),
            notice => !(playing && notice.solved_by_playing() && now >= p.since + SETTLE),
        });
        if self.quiet.as_ref().is_some_and(|(_, until)| *until <= now) && self.held_at.is_none() {
            self.quiet = None;
        }
        let level = self.level;
        let closed = &self.closed;
        let problem = self
            .states
            .iter_mut()
            .chain(self.events.iter_mut())
            .filter(|p| p.notice.allowed(level) && !closed.contains_key(&p.notice.key()))
            .filter(|p| now >= p.since + settle(&p.notice))
            .min_by_key(|p| p.notice.rank());
        self.current = match (&self.quiet, problem) {
            (Some((notice, _)), _) if notice.allowed(level) => {
                Some(Card { notice: notice.clone(), count: 1 })
            }
            (_, Some(problem)) => {
                problem.shown = true;
                Some(Card { notice: problem.notice.clone(), count: problem.count })
            }
            _ => None,
        };
        self.current.clone()
    }

    /// The card last settled by [`Self::update`].
    pub fn current(&self) -> Option<&Card> {
        self.current.as_ref()
    }

    /// The user closed the card.
    pub fn close(&mut self, now: Instant) {
        let Some(card) = self.current.take() else { return };
        let key = card.notice.key();
        if card.notice.kind() == Kind::Quiet {
            self.quiet = None;
            if matches!(card.notice, Notice::Failed(_)) {
                self.closed.insert(key, now);
            }
        } else {
            self.events.retain(|p| p.notice.key() != key);
            self.closed.insert(key, now);
        }
        self.held_at = None;
    }

    /// The pointer rests on the card (or left it): its time stands still.
    pub fn hold(&mut self, held: bool, now: Instant) {
        match (held, self.held_at) {
            (true, None) => self.held_at = Some(now),
            (false, Some(from)) => {
                if let Some((_, until)) = self.quiet.as_mut() {
                    *until += now.saturating_duration_since(from);
                }
                self.held_at = None;
            }
            _ => {}
        }
    }

    /// When the screen changes next without anything else happening.
    pub fn next_change(&self, now: Instant) -> Option<Instant> {
        let expiry = self.quiet.as_ref().filter(|_| self.held_at.is_none()).map(|(_, at)| *at);
        let settling = self
            .states
            .iter()
            .chain(&self.events)
            .map(|p| p.since + settle(&p.notice))
            .filter(|at| *at > now);
        let picked = self
            .events
            .iter()
            .filter(|p| matches!(p.notice, Notice::PickedSongFailed { skipped: true, .. }))
            .map(|p| p.since + FAILED_LIFE)
            .filter(|at| *at > now);
        expiry.into_iter().chain(settling).chain(picked).min()
    }

    fn cooling(&self, notice: &Notice, now: Instant) -> bool {
        self.closed.get(&notice.key()).is_some_and(|at| now < *at + COOL_DOWN)
    }
}

/// Problems that may fix themselves wait; the ones that need the user do not.
fn settle(notice: &Notice) -> Duration {
    match notice {
        Notice::SongFailed(_)
        | Notice::PlaybackStopped(_)
        | Notice::PlayerUnavailable(_)
        | Notice::Unresponsive => SETTLE,
        _ => Duration::ZERO,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(start: Instant, millis: u64) -> Instant {
        start + Duration::from_millis(millis)
    }

    fn failed(text: &str) -> Notice {
        Notice::SongFailed(text.into())
    }

    /// One of each variant; the match in `kind` is what makes a new one choose.
    fn every() -> Vec<Notice> {
        vec![
            Notice::Done("Playing next".into()),
            Notice::QueueCleared,
            Notice::NotInterestedRemoved,
            Notice::NotInterestedSkipped,
            Notice::AddedToPlaylist,
            Notice::RecommendationsReset,
            Notice::SettingsImported,
            Notice::PlaybackReset,
            Notice::Shortcut("Shortcut added".into()),
            Notice::Failed("That didn't work".into()),
            Notice::SignInExpired,
            Notice::ConfirmSignIn,
            Notice::AccountUnconfirmed,
            Notice::PlaybackStopped("Playback stopped".into()),
            Notice::PlayerUnavailable("Playback isn't available".into()),
            Notice::Unresponsive,
            failed("This song is unavailable"),
            Notice::SettingsUnreadable,
            Notice::UpdateReady("1.0.0".into()),
            Notice::PickedSongFailed { text: "This song is unavailable".into(), skipped: false },
        ]
    }

    #[test]
    fn every_message_has_a_short_plain_line_and_a_kind() {
        for notice in every() {
            let text = notice.text(1);
            assert!(!text.is_empty() && text.chars().count() <= 60, "{text}");
            if notice.kind() == Kind::Attention
                && !matches!(notice, Notice::SettingsUnreadable | Notice::PlayerUnavailable(_))
            {
                assert!(notice.action().is_some(), "{notice:?} needs one button");
            }
        }
    }

    #[test]
    fn success_that_shows_on_screen_says_nothing() {
        let (mut center, t) =
            (NoticeCenter { level: Level::All, ..Default::default() }, Instant::now());
        center.push(Notice::Done("Removed from playlist".into()), t);
        assert!(center.update(t, &[], true).is_none());
    }

    #[test]
    fn a_picked_song_is_said_at_once_even_when_skipped_past() {
        let (mut center, t) = (NoticeCenter::default(), Instant::now());
        let picked = Notice::PickedSongFailed { text: "no".into(), skipped: false };
        center.push(picked.clone(), t);
        assert!(center.update(t, &[], false).unwrap().notice.action().is_some());
        let card = center.update(at(t, 500), &[], true).unwrap();
        assert!(card.notice.action().is_none(), "nothing to retry after a skip");
        assert!(center.update(at(t, 5_000), &[], true).is_some());
        assert!(center.update(at(t, 6_001), &[], true).is_none());
        // Closed, then picked again: said again.
        center.push(picked.clone(), at(t, 7_000));
        assert!(center.update(at(t, 7_000), &[], false).is_some());
        center.close(at(t, 7_100));
        center.push(picked, at(t, 7_200));
        assert!(center.update(at(t, 7_200), &[], false).is_some());
    }

    #[test]
    fn an_update_has_no_card() {
        let (mut center, t) =
            (NoticeCenter { level: Level::All, ..Default::default() }, Instant::now());
        center.push(Notice::UpdateReady("1.0.0".into()), t);
        assert!(center.update(t, &[], true).is_none());
    }

    #[test]
    fn one_card_at_a_time_and_a_new_one_replaces() {
        let (mut center, t) = (NoticeCenter::default(), Instant::now());
        center.push(Notice::QueueCleared, t);
        center.push(Notice::NotInterestedRemoved, t);
        assert_eq!(center.update(t, &[], true).unwrap().notice, Notice::NotInterestedRemoved);
        assert!(center.update(at(t, 6_001), &[], true).is_none());
    }

    #[test]
    fn ten_failing_skips_say_one_thing_at_most() {
        // The app recovers: nothing at all.
        let (mut center, t) = (NoticeCenter::default(), Instant::now());
        for i in 0..10 {
            center.push(failed("no"), at(t, i * 100));
            assert!(center.update(at(t, i * 100), &[], false).is_none());
        }
        assert!(center.update(at(t, 3_000), &[], true).is_none());
        assert!(center.update(at(t, 9_000), &[], false).is_none());
        // It does not: one card that counts.
        let mut center = NoticeCenter::default();
        for i in 0..10 {
            center.push(failed("no"), at(t, i * 100));
        }
        assert!(center.update(at(t, 2_000), &[], false).is_none(), "still settling");
        let card = center.update(at(t, 2_901), &[], false).unwrap();
        assert_eq!(card.text(), "10 songs couldn't be played");
        // Solved: gone by itself.
        assert!(center.update(at(t, 3_000), &[], true).is_none());
    }

    #[test]
    fn a_state_leaves_when_solved_and_a_closed_one_stays_closed_for_a_while() {
        let (mut center, t) = (NoticeCenter::default(), Instant::now());
        let expired = [Notice::SignInExpired];
        assert!(center.update(t, &expired, false).is_some());
        assert!(center.update(at(t, 100), &[], false).is_none());
        assert!(center.update(at(t, 200), &expired, false).is_some());
        center.close(at(t, 300));
        assert!(center.update(at(t, 400), &expired, false).is_none());
        assert!(center.update(at(t, 90_000), &expired, false).is_none(), "never went away");
        assert!(center.update(at(t, 90_100), &[], false).is_none());
        assert!(center.update(at(t, 90_200), &expired, false).is_some());
    }

    #[test]
    fn the_same_failure_waits_out_its_cool_down() {
        let (mut center, t) = (NoticeCenter::default(), Instant::now());
        let notice = Notice::Failed("Couldn't save".into());
        center.push(notice.clone(), t);
        center.update(t, &[], true);
        center.close(t);
        center.push(notice.clone(), at(t, 5_000));
        assert!(center.update(at(t, 5_000), &[], true).is_none());
        center.push(notice, at(t, 61_000));
        assert!(center.update(at(t, 61_000), &[], true).is_some());
    }

    #[test]
    fn the_pointer_stops_the_clock() {
        let (mut center, t) = (NoticeCenter::default(), Instant::now());
        center.push(Notice::AddedToPlaylist, t);
        center.hold(true, at(t, 1_000));
        assert!(center.update(at(t, 20_000), &[], true).is_some());
        center.hold(false, at(t, 20_000));
        assert!(center.update(at(t, 22_000), &[], true).is_some());
        assert!(center.update(at(t, 23_001), &[], true).is_none());
    }

    #[test]
    fn the_setting_filters() {
        let t = Instant::now();
        let shows = |level, notice: Notice| {
            let mut center = NoticeCenter { level, ..NoticeCenter::default() };
            center.push(notice, t);
            center.update(at(t, 2_000), &[], false).is_some()
        };
        assert!(shows(Level::All, Notice::RecommendationsReset));
        assert!(!shows(Level::Important, Notice::RecommendationsReset));
        assert!(shows(Level::Important, Notice::QueueCleared));
        assert!(shows(Level::Important, failed("no")));
        assert!(!shows(Level::Off, Notice::QueueCleared));
        assert!(!shows(Level::Off, failed("no")));
        let mut off = NoticeCenter { level: Level::Off, ..NoticeCenter::default() };
        assert!(off.update(t, &[Notice::SignInExpired], false).is_some());
        assert_eq!(Level::from_setting(None), Level::Important);
    }
}
