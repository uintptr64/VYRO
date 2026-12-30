#[path = "../tests/common/mod.rs"]
mod common;

use common::{print_simulation, run_simulation};

fn main() {
    let result = run_simulation();
    print_simulation(&result);
}
