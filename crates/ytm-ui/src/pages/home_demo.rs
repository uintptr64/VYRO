//! Made-up curated cards for the demo shell, screenshots and tests.

use ytm_api::Artwork;

use crate::route::Route;
use crate::view_model::{HomeCard, HomeOpen, HomeVm};

fn card(kind: &str, index: usize, title: &str, subtitle: &str, covers: usize) -> HomeCard {
    let id = format!("demo_{kind}_{index:02}");
    let seed = 0x51DE + index as u64 * 7919 + kind.len() as u64 * 104_729;
    HomeCard {
        title: title.to_owned(),
        subtitle: subtitle.to_owned(),
        covers: (0..covers).map(|n| Artwork::generated(seed + n as u64 * 31, 544)).collect(),
        open: if kind == "mix" {
            HomeOpen::Mix
        } else {
            HomeOpen::Page(Route::Playlist { id: "PLdemo_discover".to_owned() })
        },
        play: Some("PLdemo_discover".to_owned()),
        id,
    }
}

/// Eight quick cards, releases, genres and mixes.
pub fn demo_home() -> HomeVm {
    let list = |kind: &str, covers: usize, names: &[(&str, &str)]| {
        names
            .iter()
            .enumerate()
            .map(|(index, (title, line))| card(kind, index, title, line, covers))
            .collect::<Vec<_>>()
    };
    HomeVm {
        loading: false,
        quick: list(
            "quick",
            1,
            &[
                ("Liked songs", ""),
                ("Night Drive", ""),
                ("Low Light", ""),
                ("Morning Coffee", ""),
                ("Signals", ""),
                ("Deep Focus", ""),
                ("Afterglow", ""),
                ("Crossings", ""),
            ],
        )
        .into_iter()
        .enumerate()
        .map(|(index, mut card)| {
            if index == 0 {
                card.open = HomeOpen::Page(Route::Playlist { id: "LM".to_owned() });
                card.play = Some("LM".to_owned());
            }
            card
        })
        .collect(),
        releases: list(
            "release",
            1,
            &[
                ("Glass Tides", "Single · Mara Lune"),
                ("Paper Satellites", "Album · The Quiet North"),
                ("Amber Static", "EP · Kite & Ember"),
                ("Night Ferry", "Album · Sol Harbour"),
                ("Velvet Engine", "Single · Ivo Marsh"),
                ("Slow Comet", "Album · Nova Vale"),
                ("Signal Fire", "Single · Ada Voss"),
            ],
        )
        .into(),
        genres: list(
            "genre",
            3,
            &[("Indie", ""), ("Electronic", ""), ("Jazz", ""), ("Hip-hop", ""), ("Folk", "")],
        )
        .into(),
        genres_are_mixes: false,
        discover: list(
            "mix",
            4,
            &[
                ("Your Discover mix", "Artists close to Nova Vale you have not played"),
                ("Deep cuts", "Songs you skipped past on albums you love"),
                ("Replay", "What you played most last month"),
                ("Something different", "A step outside your usual genres"),
                ("Evening", "Calm songs you play after dark"),
                ("Fresh finds", "New songs by artists you follow"),
                ("Old favourites", "Not played since the summer"),
            ],
        )
        .into(),
    }
}
