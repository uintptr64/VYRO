//! Write-blocked state shared by page and widget renderers.
//!
//! While the account is being checked, cannot be confirmed, or the session has
//! expired/been signed out, buttons that change remote state must look disabled
//! and explain why. The shell banner carries the full account-state message;
//! controls read the current reason from egui's temporary data and expose it as
//! a hover tooltip (and accessible disabled state).

use egui::{Context, Id};
use ytm_api::AccountState;

use crate::view_model::ViewModel;

fn key() -> Id {
    Id::unique("ytm-write-block-reason")
}

/// Why writes are blocked for this view model, or `None` when writes are allowed.
pub fn reason_for(vm: &ViewModel) -> Option<&'static str> {
    if vm.account_checking {
        Some("Your account is still being checked. Try again in a moment.")
    } else if vm.account_unconfirmed {
        Some("Signed in, but the account could not be confirmed yet. Try again.")
    } else if vm.account_context_invalid {
        Some("We couldn't confirm your account details. Try again.")
    } else {
        match vm.account {
            AccountState::SignedOut => Some("Sign in to like songs and change playlists"),
            AccountState::Expired => Some("Sign in again to like songs and change playlists"),
            AccountState::SignedIn(_) => None,
        }
    }
}

/// Stores the reason for controls rendered later in the same frame.
pub fn set_current(ctx: &Context, reason: Option<&str>) {
    ctx.data_mut(|data| match reason {
        Some(reason) => {
            data.insert_temp(key(), reason.to_owned());
        }
        None => {
            data.remove_temp::<String>(key());
        }
    });
}

/// Current write-block reason in this UI context, if any.
pub fn current(ctx: &Context) -> Option<String> {
    ctx.data(|data| data.get_temp::<String>(key()))
}
