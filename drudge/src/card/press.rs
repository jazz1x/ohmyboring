//! `drudge card press <file>` — the morning card's buttons, handled here instead of by the hermes
//! plugin `boring-card` (`agents/hermes/plugins/boring-card`, `agents/slack/card_press.py`,
//! `card_effects.py`, `card_delegate.py`).
//!
//! hermes hands every Slack button press and modal submission to the shell hook
//! (`drudge hook hermes-card`, [`crate::hook::hermes_card`]); the hook writes the event to a file
//! and starts this command detached, so a model call or a merge that takes minutes never holds
//! hermes's event loop. This command does everything the plugin's two handlers did, in the same
//! order, with the same requests: [`parse`] reads the press and holds the decision table,
//! [`live`] is the event log, the door and Slack, [`delegate`] is the model's seat, [`flow`] is
//! the handler. How the card changes is [`crate::card::view::press`].

pub mod delegate;
pub mod flow;
pub mod live;
pub mod parse;
pub mod tidy;
pub mod types;
