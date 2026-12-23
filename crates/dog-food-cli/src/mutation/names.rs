//! What the tests of a JavaScript package are called. The test runners tell a
//! test by its name, which tests of other files may have too. Such a name says
//! nothing by itself, so those tests are known as "file > name": here, in
//! dgf's Vitest runner and in the switch.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;

/// The names that tests of several files have, with what each of those tests is
/// known as.
#[derive(Debug, Default)]
pub struct Names(HashMap<String, BTreeSet<String>>);

impl Names {
    /// From every test's name and file.
    pub fn of<'t>(tests: impl Iterator<Item = (String, &'t str)>) -> Names {
        let mut names: HashMap<String, BTreeSet<String>> = HashMap::new();
        for (name, file) in tests {
            let known_as = in_file(&name, file);
            names.entry(name).or_default().insert(known_as);
        }
        names.retain(|_, tests| tests.len() > 1);
        Names(names)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// What the test `name` of `file` is known as.
    pub fn known_as(&self, name: &str, file: &str) -> String {
        match self.0.contains_key(name) {
            true => in_file(name, file),
            false => name.to_string(),
        }
    }

    /// Every test called `name`; none when only one test has that name.
    pub fn tests_called(&self, name: &str) -> impl Iterator<Item = &String> {
        self.0.get(name).into_iter().flatten()
    }

    /// Writes them for the test processes, with the `package` folder that
    /// the files are in.
    pub fn write(&self, to: &Path, package: &Path) -> std::io::Result<()> {
        let names: BTreeSet<&String> = self.0.keys().collect();
        let root = package.to_string_lossy().replace('\\', "/");
        let text = serde_json::json!({ "root": root, "names": names });
        std::fs::write(to, text.to_string())
    }
}

fn in_file(name: &str, file: &str) -> String {
    format!("{} > {name}", file.replace('\\', "/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_name_that_two_files_have_gets_the_file() {
        let tests = [
            ("renders", "src\\a.test.ts"),
            ("renders", "src/b.test.ts"),
            ("saves", "src/a.test.ts"),
            // Twice in one file: nothing tells these apart.
            ("saves", "src/a.test.ts"),
        ];
        let names = Names::of(tests.iter().map(|(name, file)| (name.to_string(), *file)));
        assert_eq!(
            names.known_as("renders", "src\\a.test.ts"),
            "src/a.test.ts > renders"
        );
        assert_eq!(names.known_as("saves", "src/a.test.ts"), "saves");
        assert_eq!(names.tests_called("renders").count(), 2);
        assert_eq!(names.tests_called("saves").count(), 0);
        assert!(Names::of(std::iter::empty()).is_empty());
    }
}
