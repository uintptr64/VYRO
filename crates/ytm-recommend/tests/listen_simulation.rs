mod common;

use common::{print_listen_simulation, run_listen_simulation};

#[test]
fn listener_without_swipes_learns_and_adapts() {
    let result = run_listen_simulation();
    print_listen_simulation(&result);
    assert_eq!(result.diversity_violations, 0);
    assert!(
        result.trained_hit > result.popularity_hit + 0.20,
        "trained {:.3} vs popularity {:.3}",
        result.trained_hit,
        result.popularity_hit
    );
    assert!(
        result.trained_hit > result.untrained_hit + 0.20,
        "trained {:.3} vs untrained {:.3}",
        result.trained_hit,
        result.untrained_hit
    );
    assert!(
        result.taste_change_hit > result.taste_change_popularity + 0.10,
        "taste change {:.3} vs popularity {:.3}",
        result.taste_change_hit,
        result.taste_change_popularity
    );
    assert!(
        result.taste_change_hit > result.taste_change_untrained + 0.10,
        "taste change {:.3} vs untrained {:.3}",
        result.taste_change_hit,
        result.taste_change_untrained
    );
}
