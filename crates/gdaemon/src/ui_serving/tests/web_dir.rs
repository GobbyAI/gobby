//! Each expectation is what `find_web_dir` (`src/gobby/cli/utils_ui.py:66-112`) returned for
//! the same files. Python returns a relative `ui.web_dir` as it is, where the native search
//! returns the folder it names.

use std::path::Path;

use gobby_core::vite_process::Environment;

use crate::ui_serving::web_dir::WebDirSearch;

const GOBBY: &str = "[project]\nname = \"gobby\"\n";

/// A temp dir, with files that are empty unless they say otherwise.
struct Disk(tempfile::TempDir);

/// One search. Each path is below the temp dir, and the configured one only if it starts with
/// a slash.
#[derive(Clone, Copy)]
struct Search {
    configured: Option<&'static str>,
    source_required: bool,
    cwd: &'static str,
    package: Option<&'static str>,
}

const FROM_CHECKOUT: Search = Search {
    configured: None,
    source_required: true,
    cwd: "checkout",
    package: None,
};

const FROM_ELSEWHERE: Search = Search {
    cwd: "elsewhere",
    ..FROM_CHECKOUT
};

impl Disk {
    /// A Gobby checkout with a web source folder, and a folder that is in none.
    fn new() -> Self {
        let disk = Self(tempfile::tempdir().expect("temp dir"));
        disk.checkout("checkout", Some(GOBBY));
        disk.file("checkout/web/package.json", "");
        disk.folder("elsewhere");
        disk
    }

    fn path(&self) -> &Path {
        self.0.path()
    }

    fn folder(&self, path: &str) {
        std::fs::create_dir_all(self.path().join(path)).expect("create a folder");
    }

    fn file(&self, path: &str, text: &str) {
        let path = self.path().join(path);
        let folder = path.parent().expect("a file has a folder");
        std::fs::create_dir_all(folder).expect("create a folder");
        std::fs::write(path, text).expect("write a file");
    }

    /// What marks a folder as a Gobby checkout, with `pyproject` in its `pyproject.toml`.
    fn checkout(&self, path: &str, pyproject: Option<&str>) {
        self.folder(&format!("{path}/src/gobby/install/shared"));
        if let Some(text) = pyproject {
            self.file(&format!("{path}/pyproject.toml"), text);
        }
    }

    /// What `search` finds, as a path below the temp dir.
    fn find(&self, search: Search) -> Option<String> {
        let root = self.path();
        let configured = search.configured.map(|path| match path.strip_prefix('/') {
            Some(below) => root.join(below).display().to_string(),
            None => path.to_owned(),
        });
        let environment = Environment::from([("HOME".into(), root.join("user").into())]);
        let found = WebDirSearch {
            configured: configured.as_deref(),
            source_required: search.source_required,
            cwd: Some(&root.join(search.cwd)),
            package: search.package.map(|path| root.join(path)).as_deref(),
            environment: &environment,
        }
        .find()?;
        let below = found.strip_prefix(root).unwrap_or(&found);
        Some(below.display().to_string())
    }
}

/// `src/gobby/cli/utils_ui.py:86-90`: a configured folder that does not count is passed over.
#[test]
fn configured_folder_comes_first_if_it_counts() {
    let disk = Disk::new();
    disk.file("configured/package.json", "");
    disk.file("user/ui/package.json", "");
    disk.folder("empty");
    let find = |configured, search| {
        disk.find(Search {
            configured: Some(configured),
            ..search
        })
    };

    assert_eq!(
        [
            ("absolute", find("/configured", FROM_CHECKOUT)),
            ("below the home", find("~/ui", FROM_ELSEWHERE)),
            ("relative", find("../configured", FROM_ELSEWHERE)),
            ("empty", find("/empty", FROM_CHECKOUT)),
            ("missing", find("/missing", FROM_CHECKOUT)),
            ("missing, with no other", find("/missing", FROM_ELSEWHERE)),
        ],
        [
            ("absolute", Some("configured".to_owned())),
            ("below the home", Some("user/ui".to_owned())),
            ("relative", Some("elsewhere/../configured".to_owned())),
            ("empty", Some("checkout/web".to_owned())),
            ("missing", Some("checkout/web".to_owned())),
            ("missing, with no other", None),
        ]
    );
}

/// `src/gobby/cli/utils_ui.py:92-99`: the folder is always `web` in the current one, which
/// only has to be somewhere in a checkout. `is_gobby_project` (`src/gobby/utils/dev.py:45-66`)
/// says what a checkout is.
#[test]
fn web_folder_counts_inside_a_gobby_checkout() {
    let disk = Disk::new();
    disk.folder("checkout/docs");
    disk.file("checkout/deep/web/package.json", "");
    for (path, pyproject) in [
        ("single-quotes", Some("name = 'gobby'")),
        ("another-project", Some("name = \"another\"")),
        ("no-pyproject", None),
    ] {
        disk.checkout(path, pyproject);
        disk.file(&format!("{path}/web/package.json"), "");
    }
    disk.file("no-shared-content/pyproject.toml", GOBBY);
    disk.file("no-shared-content/web/package.json", "");
    let found = [
        "checkout",
        "checkout/docs",
        "checkout/deep",
        "single-quotes",
        "another-project",
        "no-pyproject",
        "no-shared-content",
        "elsewhere",
    ]
    .map(|cwd| {
        disk.find(Search {
            cwd,
            ..FROM_CHECKOUT
        })
    });

    assert_eq!(
        found.each_ref().map(Option::as_deref),
        [
            Some("checkout/web"),
            None,
            Some("checkout/deep/web"),
            Some("single-quotes/web"),
            None,
            None,
            None,
            None,
        ]
    );
}

/// `src/gobby/cli/utils_ui.py:101-106`.
#[test]
fn installed_folder_comes_last() {
    let disk = Disk::new();
    disk.file("installed/package.json", "");
    let find = |search| {
        disk.find(Search {
            package: Some("installed"),
            ..search
        })
    };

    assert_eq!(
        [find(FROM_ELSEWHERE), find(FROM_CHECKOUT)],
        [
            Some("installed".to_owned()),
            Some("checkout/web".to_owned())
        ]
    );
}

/// `_qualifies` (`src/gobby/cli/utils_ui.py:77-84`), at each of the three places.
#[test]
fn built_folder_counts_unless_a_source_folder_is_required() {
    let disk = Disk::new();
    disk.file("built/dist/index.html", "");
    disk.checkout("built-checkout", Some(GOBBY));
    disk.file("built-checkout/web/dist/index.html", "");
    let configured = Search {
        configured: Some("/built"),
        ..FROM_CHECKOUT
    };
    let checkout = Search {
        cwd: "built-checkout",
        ..FROM_CHECKOUT
    };
    let installed = Search {
        package: Some("built"),
        ..FROM_ELSEWHERE
    };
    let find = |source_required| {
        [configured, checkout, installed].map(|search| {
            disk.find(Search {
                source_required,
                ..search
            })
        })
    };

    assert_eq!(
        find(false),
        ["built", "built-checkout/web", "built"].map(|path| Some(path.to_owned()))
    );
    assert_eq!(find(true), [Some("checkout/web".to_owned()), None, None]);
}

/// `src/gobby/cli/utils_ui.py:92-95`: the search goes on without a current folder.
#[test]
fn unreadable_current_folder_is_passed_over() {
    let disk = Disk::new();
    disk.file("installed/package.json", "");
    let installed = disk.path().join("installed");
    let found = WebDirSearch {
        configured: None,
        source_required: true,
        cwd: None,
        package: Some(&installed),
        environment: &Environment::new(),
    }
    .find();

    assert_eq!(found, Some(installed));
}
