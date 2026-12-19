//! Preapproved WebFetch hosts and workflow-draft write detection.
//! Ported from `core/src/tool/webfetch-preapproved.ts` and
//! `core/src/permission/workflow-draft-path.ts`.

use crate::paths::{path_is_within, resolve_workspace_path};
use serde_json::Value;

pub const WORKFLOW_DRAFTS_DIR: &str = ".witcode/workflow-drafts";

const PREAPPROVED_HOSTS: &[&str] = &[
    "modelcontextprotocol.io",
    "agentskills.io",
    "docs.python.org",
    "en.cppreference.com",
    "docs.oracle.com",
    "learn.microsoft.com",
    "developer.mozilla.org",
    "go.dev",
    "pkg.go.dev",
    "www.php.net",
    "docs.swift.org",
    "kotlinlang.org",
    "ruby-doc.org",
    "doc.rust-lang.org",
    "www.typescriptlang.org",
    "react.dev",
    "angular.io",
    "vuejs.org",
    "nextjs.org",
    "expressjs.com",
    "nodejs.org",
    "bun.sh",
    "jquery.com",
    "getbootstrap.com",
    "tailwindcss.com",
    "d3js.org",
    "threejs.org",
    "redux.js.org",
    "webpack.js.org",
    "jestjs.io",
    "reactrouter.com",
    "docs.djangoproject.com",
    "flask.palletsprojects.com",
    "fastapi.tiangolo.com",
    "pandas.pydata.org",
    "numpy.org",
    "www.tensorflow.org",
    "pytorch.org",
    "scikit-learn.org",
    "matplotlib.org",
    "requests.readthedocs.io",
    "jupyter.org",
    "laravel.com",
    "symfony.com",
    "docs.spring.io",
    "hibernate.org",
    "tomcat.apache.org",
    "gradle.org",
    "maven.apache.org",
    "asp.net",
    "dotnet.microsoft.com",
    "blazor.net",
    "reactnative.dev",
    "docs.flutter.dev",
    "developer.apple.com",
    "developer.android.com",
    "keras.io",
    "spark.apache.org",
    "www.mongodb.com",
    "redis.io",
    "www.postgresql.org",
    "dev.mysql.com",
    "www.sqlite.org",
    "graphql.org",
    "prisma.io",
    "docs.getdbt.com",
    "docs.aws.amazon.com",
    "cloud.google.com",
    "kubernetes.io",
    "www.docker.com",
    "www.terraform.io",
    "www.ansible.com",
    "docs.stripe.com",
    "docs.netlify.com",
    "devcenter.heroku.com",
    "cypress.io",
    "selenium.dev",
    "docs.unity.com",
    "docs.unrealengine.com",
    "git-scm.com",
    "nginx.org",
    "httpd.apache.org",
];

const PREAPPROVED_PATH_PREFIXES: &[(&str, &[&str])] = &[
    ("wordpress.org", &["/documentation"]),
    ("huggingface.co", &["/docs"]),
    ("www.kaggle.com", &["/docs"]),
    ("vercel.com", &["/docs"]),
];

/// Port of `isWebFetchPreapprovedUrl`. Fails closed on URL parse errors and on
/// percent-encoded traversal markers in the path.
pub fn is_webfetch_preapproved_url(value: &str) -> bool {
    let Some((hostname, pathname)) = crate::permission::rule_matching::url_host_and_path(value)
    else {
        return false;
    };
    if PREAPPROVED_HOSTS.contains(&hostname.as_str()) {
        return true;
    }
    let Some((_, prefixes)) = PREAPPROVED_PATH_PREFIXES
        .iter()
        .find(|(host, _)| *host == hostname)
    else {
        return false;
    };
    let lower = pathname.to_ascii_lowercase();
    if lower.contains("%2f") || lower.contains("%5c") || lower.contains("%2e") {
        // Mirrors /%(25)*(2f|5c|2e)/iu (including double-encoded forms).
        return false;
    }
    prefixes
        .iter()
        .any(|prefix| pathname == *prefix || pathname.starts_with(&format!("{prefix}/")))
}

/// `filePath` falls strictly inside `<workingDirectory>/.witcode/workflow-drafts/`.
/// Pure string/path resolution: never touches the filesystem.
pub fn is_workflow_draft_path(file_path: &str, working_directory: &str) -> bool {
    if working_directory.is_empty() || file_path.is_empty() {
        return false;
    }
    let Ok(drafts_dir) = resolve_workspace_path(
        WORKFLOW_DRAFTS_DIR,
        working_directory,
        working_directory,
        "write",
    ) else {
        return false;
    };
    let Ok(resolved) =
        resolve_workspace_path(file_path, working_directory, working_directory, "write")
    else {
        return false;
    };
    let drafts_dir = crate::paths::normalize_lexical(&drafts_dir);
    let resolved = crate::paths::normalize_lexical(&resolved);
    resolved != drafts_dir && path_is_within(&resolved, &drafts_dir)
}

/// Only Edit and Write share the single `file_path` target eligible for draft preapproval.
pub fn is_preapproved_workflow_draft_write(
    tool_name: &str,
    input: &Value,
    working_directory: Option<&str>,
) -> bool {
    if !matches!(tool_name, "Edit" | "Write") {
        return false;
    }
    let Some(working_directory) = working_directory else {
        return false;
    };
    let Some(file_path) = input.get("file_path").and_then(Value::as_str) else {
        return false;
    };
    is_workflow_draft_path(file_path, working_directory)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn preapproved_hosts_and_prefixes() {
        assert!(is_webfetch_preapproved_url(
            "https://doc.rust-lang.org/std/"
        ));
        assert!(is_webfetch_preapproved_url(
            "https://huggingface.co/docs/transformers"
        ));
        assert!(!is_webfetch_preapproved_url(
            "https://huggingface.co/models"
        ));
        assert!(!is_webfetch_preapproved_url(
            "https://huggingface.co/docs%2f%2e%2e/x"
        ));
        assert!(!is_webfetch_preapproved_url("https://example.com/docs"));
        assert!(!is_webfetch_preapproved_url("not a url"));
    }

    #[cfg(windows)]
    const WS: &str = r"C:\ws\project";
    #[cfg(not(windows))]
    const WS: &str = "/ws/project";

    #[test]
    fn workflow_draft_path_matching() {
        let draft = format!("{WS}/.witcode/workflow-drafts/a.dwf.ts");
        assert!(is_workflow_draft_path(&draft, WS));
        assert!(is_preapproved_workflow_draft_write(
            "Write",
            &json!({"file_path": draft, "content": "x"}),
            Some(WS)
        ));
        assert!(!is_preapproved_workflow_draft_write(
            "ApplyPatch",
            &json!({"file_path": draft}),
            Some(WS)
        ));
        // Sibling directory with same prefix is not inside the drafts dir.
        assert!(!is_workflow_draft_path(
            &format!("{WS}/.witcode/workflow-drafts-other/x.ts"),
            WS
        ));
        // The drafts dir itself and traversal are rejected.
        assert!(!is_workflow_draft_path(".witcode/workflow-drafts", WS));
        assert!(!is_workflow_draft_path(
            ".witcode/workflow-drafts/../config.json",
            WS
        ));
        // Overflowing `..` escapes.
        assert!(!is_workflow_draft_path("../../outside.ts", WS));
        assert!(!is_preapproved_workflow_draft_write(
            "Write",
            &json!({"file_path": draft}),
            None
        ));
    }
}
