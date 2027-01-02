mod common;

use common::{print_simulation, run_simulation};

#[test]
fn simulated_users_learn_clearly_better_than_baselines() {
    let result = run_simulation();
    print_simulation(&result);

    assert_eq!(result.disregarded_returned, 0);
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
        result.taste_change_hit > result.taste_change_popularity + 0.15,
        "taste change {:.3} vs popularity {:.3}",
        result.taste_change_hit,
        result.taste_change_popularity
    );
    assert!(
        result.taste_change_hit > result.taste_change_untrained + 0.15,
        "taste change {:.3} vs untrained {:.3}",
        result.taste_change_hit,
        result.taste_change_untrained
    );
    assert!(
        (0.10..0.30).contains(&result.exploration_share),
        "exploration share {:.3}",
        result.exploration_share
    );
}
