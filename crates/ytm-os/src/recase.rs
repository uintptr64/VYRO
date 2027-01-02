//! Shortcuts made before the name was spelled "Vyro" keep their old letter case until
//! they are renamed. Windows finds them under either spelling, so this only changes
//! what is shown, and it can never leave two.

use std::path::Path;

/// Renames the entry of `parent` that is `name` in another letter case to `name`.
fn recase(parent: &Path, name: &str) {
    let Ok(entries) = std::fs::read_dir(parent) else { return };
    for entry in entries.flatten() {
        let found = entry.file_name();
        if found.to_str().is_some_and(|found| found != name && found.eq_ignore_ascii_case(name)) {
            let _ = std::fs::rename(entry.path(), parent.join(name));
        }
    }
}

/// Respells the Start menu folder and our shortcuts. Nothing is created.
pub(crate) fn recase_shortcuts(programs: &Path, desktop: &Path, name: &str) {
    recase(programs, name);
    let folder = programs.join(name);
    recase(&folder, &format!("{name}.lnk"));
    recase(&folder, &format!("Uninstall {name}.lnk"));
    recase(desktop, &format!("{name}.lnk"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_shortcuts_take_the_new_spelling_without_a_second_one() {
        let root = std::env::temp_dir().join(format!("vyro-recase-{}", std::process::id()));
        let (programs, desktop) = (root.join("programs"), root.join("desktop"));
        std::fs::create_dir_all(programs.join("VYRO")).unwrap();
        std::fs::create_dir_all(&desktop).unwrap();
        for file in [programs.join("VYRO/VYRO.lnk"), programs.join("VYRO/Uninstall VYRO.lnk")] {
            std::fs::write(file, b"x").unwrap();
        }
        recase_shortcuts(&programs, &desktop, "Vyro");
        let names = |dir: &Path| {
            let mut names: Vec<String> = std::fs::read_dir(dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };
        assert_eq!(names(&programs), ["Vyro"]);
        assert_eq!(names(&programs.join("Vyro")), ["Uninstall Vyro.lnk", "Vyro.lnk"]);
        assert!(names(&desktop).is_empty(), "nothing is created");
        let _ = std::fs::remove_dir_all(root);
    }
}
