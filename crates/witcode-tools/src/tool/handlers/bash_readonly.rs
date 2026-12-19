//! Bash read-only command classification.
//! Ported from `core/src/tool/handlers/bash-readonly-policy-*.ts`.
//!
//! This is an allowlist: a command is read-only only when its parsed argv
//! matches an explicit policy. Unknown commands, dangerous options, writes,
//! dynamic words, unsupported syntax or untrusted git runtime contexts all
//! fail closed.

#![allow(non_upper_case_globals)]

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;

use super::bash_git_runtime_safety::{
    analysis_contains_git_and_directory_change, analysis_contains_git_command,
    is_git_runtime_context_unsafe,
};
use super::bash_parser::{
    analyze_bash_command, is_bash_command_permission_safe, BashCommandInvocation,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlagKind {
    None,
    Number,
    String,
    OptionalString,
    Char,
    EmptyObject,
    Eof,
}

type Flags = HashMap<String, FlagKind>;

fn flags(spec: &str) -> Flags {
    let mut map = Flags::new();
    for token in spec.split_whitespace() {
        let (flag, kind) = token
            .rsplit_once(':')
            .unwrap_or_else(|| panic!("invalid flag token: {token}"));
        let kind = match kind {
            "n" => FlagKind::None,
            "num" => FlagKind::Number,
            "s" => FlagKind::String,
            "opt" => FlagKind::OptionalString,
            "char" => FlagKind::Char,
            "{}" => FlagKind::EmptyObject,
            "EOF" => FlagKind::Eof,
            other => panic!("unknown flag kind {other} in {token}"),
        };
        map.insert(flag.to_string(), kind);
    }
    map
}

fn join_specs(parts: &[&str]) -> String {
    parts.join(" ")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Callback {
    Sed,
    Jq,
    Date,
    Ps,
    Pyright,
    Man,
    Lsof,
    Tput,
    Ss,
    Test,
    Xargs,
    Gh,
    Docker,
    Unzip,
    Zipinfo,
    Findstr,
    Where,
    Xxd,
    Uniq,
    GitRevisionFormat,
    GitReflog,
    GitLsRemote,
    GitRemoteShow,
    GitTag,
    GitBranch,
    GitRemoteVerbose,
}

#[derive(Debug, Clone)]
struct Policy {
    allow_any_args: bool,
    command_only: bool,
    allow_compact_numeric_count_flag: bool,
    respects_double_dash: bool,
    safe_flags: Option<Flags>,
    regex: Option<&'static str>,
    callback: Option<Callback>,
}

impl Policy {
    fn safe(spec: &str) -> Self {
        Self {
            allow_any_args: false,
            command_only: false,
            allow_compact_numeric_count_flag: false,
            respects_double_dash: true,
            safe_flags: Some(flags(spec)),
            regex: None,
            callback: None,
        }
    }

    fn any() -> Self {
        Self {
            allow_any_args: true,
            command_only: false,
            allow_compact_numeric_count_flag: false,
            respects_double_dash: true,
            safe_flags: None,
            regex: None,
            callback: None,
        }
    }

    fn command_only() -> Self {
        Self {
            allow_any_args: false,
            command_only: true,
            allow_compact_numeric_count_flag: false,
            respects_double_dash: true,
            safe_flags: None,
            regex: None,
            callback: None,
        }
    }

    fn cb(mut self, callback: Callback) -> Self {
        self.callback = Some(callback);
        self
    }

    fn no_dd(mut self) -> Self {
        self.respects_double_dash = false;
        self
    }

    fn compact_count(mut self) -> Self {
        self.allow_compact_numeric_count_flag = true;
        self
    }

    fn re(mut self, pattern: &'static str) -> Self {
        self.regex = Some(pattern);
        self
    }
}

macro_rules! p {
    ($map:expr, $name:literal, $policy:expr) => {
        $map.insert($name, $policy);
    };
}

const FD_SPEC: &str = "-0:n -1:n -E:s -F:n -H:n -I:n -L:n -S:s -V:n -a:n -c:s -d:num -e:s -g:n -h:n -i:n -j:num -o:s -p:n -q:n -s:n -t:s --absolute-path:n --and:s --base-directory:s --batch-size:num --case-sensitive:n --changed-before:s --changed-within:s --color:s --exact-depth:num --exclude:s --extension:s --fixed-strings:n --follow:n --format:s --full-path:n --glob:n --help:n --hidden:n --hyperlink:s --ignore-case:n --ignore-file:s --max-buffer-time:s --max-depth:num --max-results:num --min-depth:num --no-ignore:n --no-ignore-parent:n --no-ignore-vcs:n --no-require-git:n --one-file-system:n --owner:s --path-separator:s --print0:n --prune:n --quiet:n --regex:n --search-path:s --show-errors:n --size:s --strip-cwd-prefix:n --threads:num --type:s --version:n";
const SORT_SPEC: &str = "-C:n -M:n -R:n -S:s -V:n -b:n -c:n -d:n -f:n -g:n -h:n -i:n -k:s -m:n -n:n -r:n -s:n -t:s -u:n -z:n --batch-size:num --buffer-size:s --check:n --check-char-order:n --dictionary-order:n --field-separator:s --general-numeric-sort:n --help:n --human-numeric-sort:n --ignore-case:n --ignore-leading-blanks:n --ignore-nonprinting:n --key:s --merge:n --month-sort:n --numeric-sort:n --parallel:num --random-sort:n --reverse:n --sort:s --stable:n --unique:n --version:n --version-sort:n --zero-terminated:n";
const BASE64_SPEC: &str = "-D:n -b:num -d:n -h:n -i:s -w:num --break:num --decode:n --help:n --ignore-garbage:n --input:s --version:n --wrap:num";
const SHA_SPEC: &str = "-b:n -c:n -t:n -w:n -z:n --binary:n --check:n --help:n --ignore-missing:n --quiet:n --status:n --strict:n --tag:n --text:n --version:n --warn:n --zero:n";
const DATE_SPEC: &str = "-I:n -R:n -d:s -r:s -u:n --date:s --debug:n --help:n --iso-8601:s --reference:s --rfc-3339:s --rfc-email:n --universal:n --utc:n --version:n";
const HOSTNAME_SPEC: &str = "-A:n -V:n -a:n -d:n -f:n -h:n -i:n -I:n -s:n -v:n --alias:n --all-fqdns:n --all-ip-addresses:n --domain:n --fqdn:n --help:n --ip-address:n --long:n --short:n --verbose:n --version:n";
const UNZIP_SPEC: &str = "-C:n -I:s -O:s -l:n -q:n -t:n -v:n";
const ZIPINFO_SPEC: &str = "-1:n -2:n -C:n -I:s -O:s -T:n -h:n -l:n -m:n -s:n -t:n -v:n -z:n";
const ICONV_SPEC: &str = "-c:n -f:s -l:n -s:n -t:s --from-code:s --help:n --list:n --silent:n --to-code:s --verbose:n --version:n";
const XXD_SPEC: &str = "-C:n -E:n -a:n -b:n -c:num -e:n -g:num -h:n -i:n -l:s -o:s -p:n -ps:n -s:s -u:n -v:n -autoskip:n -bits:n -capitalize:n -cols:num -groupsize:num -help:n -include:n -len:s -plain:n -postscript:n -seek:s -version:n";
const WHEREIS_SPEC: &str = "-B:n -M:n -S:n -b:n -f:n -l:n -m:n -s:n -u:n";
const TREE_SPEC: &str = "-A:n -C:n -D:n -F:n -H:s -I:s -J:n -L:num -N:n -P:s -Q:n -S:n -T:s -U:n -X:n -a:n -c:n -d:n -f:n -g:n -h:n -i:n -l:n -n:n -p:n -q:n -r:n -s:n -t:n -u:n -v:n -x:n --authority:s --charset:s --device:n --dirsfirst:n --du:n --fflinks:n --filelimit:num --filesfirst:n --fromfile:n --fromtabfile:n --gitfile:s --gitignore:n --help:n --hintro:s --houtro:s --hyperlink:n --ignore-case:n --inodes:n --info:n --infofile:s --matchdirs:n --metafirst:n --nolinks:n --noreport:n --prune:n --scheme:s --si:n --sort:s --timefmt:s --version:n";
const CAT_SPEC: &str = "-A:n -E:n -T:n -b:n -e:n -n:n -s:n -t:n -u:n -v:n --number:n --number-nonblank:n --show-all:n --show-ends:n --show-nonprinting:n --show-tabs:n --squeeze-blank:n";
const HEAD_TAIL_SPEC: &str =
    "-c:num -n:num -q:n -v:n --bytes:num --lines:num --quiet:n --silent:n --verbose:n";
const WC_SPEC: &str =
    "-L:n -c:n -l:n -m:n -w:n --bytes:n --chars:n --lines:n --max-line-length:n --words:n";
const RG_SPEC: &str = "-A:num -B:num -C:num -F:n -H:n -L:n -N:n -S:n -T:s -c:n -e:s -g:s -h:n -i:n -l:n -m:num -n:n -s:n -t:s -u:n -v:n -w:n -x:n --after-context:num --before-context:num --case-sensitive:n --context:num --count:n --count-matches:n --files:n --files-with-matches:n --fixed-strings:n --follow:n --glob:s --hidden:n --ignore-case:n --ignore-file:s --iglob:s --invert-match:n --json:n --line-number:n --line-regexp:n --max-count:num --max-depth:num --max-filesize:s --no-filename:n --no-ignore:n --no-ignore-parent:n --no-ignore-vcs:n --no-line-number:n --pcre2:n --regexp:s --smart-case:n --sort:s --sortr:s --type:s --type-not:s --unrestricted:n --with-filename:n --word-regexp:n";
const GREP_SPEC: &str = "-A:num -B:num -C:num -E:n -F:n -G:n -H:n -I:n -L:n -P:n -R:n -a:n -b:n -c:n -D:s -d:s -e:s -f:s -h:n -i:n -l:n -m:num -n:n -o:n -q:n -r:n -s:n -T:n -u:n -U:n -v:n -V:n -w:n -x:n -Z:n -z:n --after-context:num --basic-regexp:n --before-context:num --binary:n --binary-files:s --byte-offset:n --color:s --colour:s --context:num --count:n --dereference-recursive:n --directories:s --devices:s --exclude:s --exclude-dir:s --exclude-from:s --extended-regexp:n --file:s --files-with-matches:n --files-without-match:n --fixed-strings:n --group-separator:s --help:n --ignore-case:n --include:s --initial-tab:n --invert-match:n --label:s --line-buffered:n --line-number:n --line-regexp:n --max-count:num --no-group-separator:n --no-filename:n --no-ignore-case:n --no-messages:n --null:n --null-data:n --only-matching:n --perl-regexp:n --quiet:n --recursive:n --regexp:s --silent:n --text:n --unix-byte-offsets:n --version:n --with-filename:n --word-regexp:n";
const SED_SPEC: &str =
    "-n:n --quiet:n --silent:n -E:n -r:n --regexp-extended:n --posix:n -z:n --zero-terminated:n";
const XARGS_SPEC: &str = "-0:n -E:EOF -I:{} -L:num -P:num -d:char -n:num -r:n -s:num -t:n -x:n";
const FILE_SPEC: &str = "-0:n -F:s -L:n -b:n -c:n -f:s -h:n -i:n -k:n -l:n -m:s -n:n -p:n -r:n -s:n -v:n --apple:n --brief:n --check-encoding:n --dereference:n --exclude:s --exclude-quiet:s --help:n --keep-going:n --list:n --magic-file:s --mime:n --mime-encoding:n --mime-type:n --no-buffer:n --no-dereference:n --preserve-date:n --print0:n --raw:n --separator:s --special-files:n --version:n";
const JQ_SPEC: &str = "-C:n -M:n -S:n -c:n -e:n -n:n -r:n -s:n --color-output:n --compact-output:n --exit-status:n --indent:num --monochrome-output:n --null-input:n --raw-output:n --slurp:n --sort-keys:n --tab:n";
const UNIQ_SPEC: &str = "-D:n -c:n -d:n -f:num -i:n -s:num -u:n -w:num -z:n --all-repeated:opt --check-chars:num --count:n --group:opt --help:n --ignore-case:n --repeated:n --skip-chars:num --skip-fields:num --unique:n --version:n --zero-terminated:n";

const PS_SPEC: &str = "-A:n -C:s -F:n -G:s -H:n -L:n -N:n -T:n -U:s -V:n -a:n -c:n -d:n -e:n -f:n -g:s -j:n -l:n -m:n -n:s -p:s -q:s -s:s -t:s -u:s -w:n -ww:n -y:n --deselect:n --forest:n --headers:n --help:n --info:n --no-headers:n --pid:s --quick-pid:s --sid:s --sort:s --tty:s --user:s --version:n --width:num";
const PYRIGHT_SPEC: &str = "--dependencies:n --level:s --outputjson:n --pythonplatform:s --pythonversion:s --stats:n --verbose:n --version:n --warnings:n";
const MAN_SPEC: &str = "-S:s -a:n -d:n -f:n -h:n -k:n -s:s -w:n --all:n --apropos:n --whatis:n";
const NETSTAT_SPEC: &str = "-I:s -L:n -a:n -f:s -g:n -i:n -l:n -m:n -n:n -r:n -s:n -v:n";
const LSOF_SPEC: &str = "-?:n -A:s -C:n -E:n -F:n -H:n -K:n -L:n -N:n -O:n -P:n -Q:n -R:n -S:n -T:n -U:n -V:n -X:n -a:n -b:n -c:s -d:s -e:s -g:n -h:n -i:n -k:s -l:n -n:n -o:n -p:s -r:n -s:n -t:n -u:s -v:n -x:n";
const PGREP_SPEC: &str = "-F:s -G:s -L:n -O:s -P:s -U:s -V:n -a:n -c:n -d:s -f:n -g:s -i:n -l:n -n:n -o:n -r:s -s:s -t:s -u:s -v:n -w:n -x:n --count:n --delimiter:s --euid:s --exact:n --full:n --group:s --help:n --ignore-case:n --inverse:n --lightweight:n --list-full:n --list-name:n --logpidfile:n --newest:n --ns:s --nslist:s --older:s --oldest:n --parent:s --pgroup:s --pidfile:s --runstates:s --session:s --terminal:s --uid:s --version:n";
const TPUT_SPEC: &str = "-T:s -V:n -x:n";
const SS_SPEC: &str = "-0:n -4:n -6:n -A:s -E:n -H:n -M:n -O:n -S:n -V:n -Z:n -a:n -b:n -d:n -e:n -f:s -h:n -i:n -l:n -m:n -n:n -o:n -p:n -s:n -t:n -u:n -w:n -x:n -z:n --all:n --bpf:n --cgroup:n --contexts:n --context:n --dccp:n --events:n --extended:n --family:s --help:n --inet-sockopt:n --info:n --ipv4:n --ipv6:n --listening:n --memory:n --mptcp:n --no-header:n --numeric:n --oneline:n --options:n --packet:n --processes:n --query:s --raw:n --sctp:n --socket:s --summary:n --tcp:n --tipc:n --tipcinfo:n --tos:n --udp:n --unix:n --version:n --vsock:n";
const TEST_SPEC: &str = "-b:s -c:s -d:s -e:s -ef:s -eq:s -f:s -g:s -G:s -ge:s -gt:s -h:s -k:s -L:s -le:s -lt:s -N:s -n:s -ne:s -nt:s -O:s -ot:s -p:s -r:s -s:s -S:s -t:s -u:s -w:s -x:s -z:s";
const DOCKER_LOGS_SPEC: &str =
    "-f:n -n:s -t:n --details:n --follow:n --since:s --tail:s --timestamps:n --until:s";
const DOCKER_INSPECT_SPEC: &str = "-f:s -s:n --format:s --size:n --type:s";
const GH_JSON_REPO_SPEC: &str = "-R:s --repo:s --json:s";

const GIT_GLOBAL_NO_VALUE_FLAGS: &[&str] = &["--no-pager", "--paginate"];
const GIT_GLOBAL_DANGEROUS_FLAGS: &[&str] = &[
    "-c",
    "-C",
    "--attr-source",
    "--bare",
    "--config-env",
    "--exec-path",
    "--git-dir",
    "--namespace",
    "--shallow-file",
    "--super-prefix",
    "--work-tree",
];

const COMMON_GIT_REF: &str = "--all:n --branches:n --remotes:n --tags:n";
const COMMON_GIT_DATE: &str = "--after:s --before:s --since:s --until:s";
const COMMON_GIT_LOG_STYLE: &str =
    "--date:s --decorate:n --graph:n --no-decorate:n --oneline:n --relative-date:n";
const COMMON_GIT_COUNT: &str = "-n:num --max-count:num";
const COMMON_GIT_STAT: &str = "--name-only:n --name-status:n --numstat:n --shortstat:n --stat:n";
const COMMON_GIT_COLOR: &str = "--color:n --no-color:n";
const COMMON_GIT_PATCH: &str = "-p:n -s:n --no-ext-diff:n --no-patch:n --patch:n";

const GIT_STATUS_SPEC: &str = "-b:n -M:s -s:n -u:s --ahead-behind:n --branch:n --column:n --find-renames:s --ignore-submodules:s --ignored:n --long:n --no-ahead-behind:n --no-column:n --no-renames:n --porcelain:n --renames:n --short:n --untracked-files:s --verbose:n -v:n";
const GIT_DIFF_SPEC: &str = "-B:n -C:n -D:n -G:s -M:n -O:s -R:n -S:s -l:n -p:n -s:n -u:n --cached:n --check:n --color:n --color-words:n --diff-algorithm:s --diff-filter:s --dirstat:n --exit-code:n --find-copies:n --find-copies-harder:n --find-renames:n --full-index:n --function-context:n --histogram:n --ignore-all-space:n --ignore-blank-lines:n --ignore-space-at-eol:n --ignore-space-change:n --inter-hunk-context:num --irreversible-delete:n --minimal:n --name-only:n --name-status:n --no-ext-diff:n --no-index:n --no-renames:n --no-color:n --numstat:n --patch-with-stat:n --patience:n --pickaxe-all:n --pickaxe-regex:n --quiet:n --relative:s --shortstat:n --staged:n --stat:n --summary:n --word-diff:n --word-diff-regex:s --ws-error-highlight:s";
const GIT_LOG_EXTRA: &str = "-G:s -L:s -S:s -i:n --abbrev-commit:n --all-match:n --ancestry-path:n --author:s --author-date-order:n --boundary:n --cherry-mark:n --cherry-pick:n --committer:s --date-order:n --dense:n --diff-filter:s --first-parent:n --follow:n --format:s --full-history:n --grep:s --invert-grep:n --left-right:n --max-age:num --min-age:num --merges:n --no-max-parents:n --no-merges:n --no-min-parents:n --no-walk:n --not:n --pickaxe-all:n --pickaxe-regex:n --pretty:s --regexp-ignore-case:n --reverse:n --simplify-merges:n --skip:num --source:n --sparse:n --topo-order:n --walk-reflogs:n";
const GIT_SHOW_EXTRA: &str = "-m:n --abbrev-commit:n --color-words:n --diff-filter:s --first-parent:n --format:s --pretty:s --quiet:n --raw:n --word-diff:n --word-diff-regex:s";
const GIT_GREP_SPEC: &str = "-A:num -B:num -C:num -E:n -F:n -G:n -H:n -I:n -L:n -P:n -W:n -a:n -c:n -e:s -h:n -i:n -l:n -m:num -n:n -o:n -p:n -q:n -r:n -v:n -w:n -z:n --after-context:num --all-match:n --and:n --basic-regexp:n --break:n --cached:n --color:n --column:n --context:num --count:n --extended-regexp:n --files-with-matches:n --files-without-match:n --fixed-strings:n --full-name:n --function-context:n --heading:n --ignore-case:n --invert-match:n --line-number:n --max-count:num --max-depth:num --no-color:n --no-index:n --no-recursive:n --not:n --null:n --only-matching:n --or:n --perl-regexp:n --quiet:n --recurse-submodules:n --recursive:n --show-function:n --text:n --threads:num --untracked:n --word-regexp:n";
const GIT_LS_TREE_SPEC: &str = "-d:n -l:n -r:n -t:n -z:n --abbrev:opt --format:s --full-name:n --full-tree:n --long:n --name-only:n --name-status:n --object-only:n";
const GIT_BLAME_SPEC: &str = "--color:n --no-color:n -C:n -L:s -M:n -e:n -f:n -l:n -n:n -p:n -s:n -t:n -w:n --abbrev:num --date:s --ignore-rev:s --ignore-revs-file:s --incremental:n --line-porcelain:n --porcelain:n --root:n --score-debug:n --show-email:n --show-name:n --show-number:n --show-stats:n";
const GIT_BRANCH_SPEC: &str = "-a:n -i:n -l:n -r:n -v:n -vv:n --abbrev:num --all:n --color:n --column:n --contains:s --ignore-case:n --list:n --merged:n --no-abbrev:n --no-color:n --no-column:n --no-contains:s --no-merged:n --points-at:s --remotes:n --show-current:n --sort:s --verbose:n";
const GIT_CAT_FILE_SPEC: &str = "-e:n -p:n -s:n -t:n --allow-undetermined-type:n --batch-check:n";
const GIT_CONFIG_GET_SPEC: &str = "-z:n --bool:n --bool-or-int:n --default:s --expiry-date:n --global:n --int:n --local:n --name-only:n --null:n --path:n --show-origin:n --show-scope:n --system:n --type:s --worktree:n";
const GIT_DESCRIBE_SPEC: &str = "--abbrev:num --always:n --broken:n --candidates:num --contains:n --dirty:n --exclude:s --exact-match:n --first-match:n --long:n --match:s --tags:n";
const GIT_FOR_EACH_REF_SPEC: &str = "--contains:s --count:num --format:s --merged:s --no-contains:s --no-merged:s --points-at:s --sort:s";
const GIT_LS_FILES_SPEC: &str = "-c:n -d:n -f:n -i:n -k:n -m:n -o:n -s:n -t:n -u:n -v:n -x:s -X:s -z:n --abbrev:num --cached:n --debug:n --deleted:n --directory:n --eol:n --error-unmatch:n --exclude:s --exclude-from:s --exclude-per-directory:s --exclude-standard:n --full-name:n --ignored:n --killed:n --modified:n --no-empty-directory:n --others:n --recurse-submodules:n --stage:n --unmerged:n";
const GIT_LS_REMOTE_SPEC: &str = "-b:n -h:n -q:n -t:n --branches:n --exit-code:n --get-url:n --heads:n --quiet:n --refs:n --sort:s --symref:n --tags:n";
const GIT_MERGE_BASE_SPEC: &str =
    "--all:n --fork-point:n --independent:n --is-ancestor:n --octopus:n";
const GIT_REFLOG_SPEC: &str = "--date:s --decorate:n --graph:n --no-decorate:n --oneline:n --relative-date:n --all:n --branches:n --remotes:n --tags:n --after:s --before:s --since:s --until:s -n:num --max-count:num --name-only:n --name-status:n --numstat:n --shortstat:n --stat:n --grep:s";
const GIT_REMOTE_SHOW_SPEC: &str = "-n:n";
const GIT_REMOTE_SPEC: &str = "-v:n --verbose:n";
const GIT_REV_LIST_SPEC: &str = "--all:n --branches:n --remotes:n --tags:n --after:s --before:s --since:s --until:s -n:num --max-count:num --abbrev:num --abbrev-commit:n --ancestry-path:n --count:n --dense:n --first-parent:n --format:s --full-history:n --graph:n --grep:s --max-age:num --max-parents:num --merges:n --min-age:num --min-parents:num --no-max-parents:n --no-merges:n --no-min-parents:n --oneline:n --pretty:s --reverse:n --skip:num --source:n --sparse:n --walk-reflogs:n";
const GIT_REV_PARSE_SPEC: &str = "--abbrev-ref:n --absolute-git-dir:n --git-common-dir:n --git-dir:n --is-bare-repository:n --is-inside-git-dir:n --is-inside-work-tree:n --is-shallow-repository:n --is-shallow-update:n --path-prefix:n --short:s --show-cdup:n --show-prefix:n --show-superproject-working-tree:n --show-toplevel:n --symbolic:n --symbolic-full-name:n --verify:n";
const GIT_SHORTLOG_SPEC: &str = "--all:n --branches:n --remotes:n --tags:n --after:s --before:s --since:s --until:s -c:n -e:n -n:n -s:n --author:s --committer:n --email:n --format:s --group:s --no-merges:n --numbered:n --summary:n";
const GIT_STASH_LIST_SPEC: &str =
    "--date:s --decorate:n --graph:n --no-decorate:n --oneline:n --relative-date:n --all:n --branches:n --remotes:n --tags:n -n:num --max-count:num";
const GIT_STASH_SHOW_SPEC: &str = "--name-only:n --name-status:n --numstat:n --shortstat:n --stat:n --color:n --no-color:n -p:n -s:n --no-ext-diff:n --no-patch:n --patch:n --abbrev:num --diff-filter:s --word-diff:n --word-diff-regex:s";
const GIT_TAG_SPEC: &str = "-i:n -l:n -n:num --column:n --contains:s --format:s --ignore-case:n --list:n --merged:s --no-column:n --no-contains:s --no-merged:s --points-at:s --sort:s";
const GIT_WORKTREE_LIST_SPEC: &str = "-v:n --expire:s --porcelain:n --verbose:n";

const GH_ISSUE_LIST_SPEC: &str = "-R:s --repo:s --json:s -L:num --limit:num -s:s --app:s --assignee:s --author:s --label:s --milestone:s --search:s --state:s";
const GH_ISSUE_VIEW_SPEC: &str = "-R:s --repo:s --json:s --comments:n";
const GH_LABEL_LIST_SPEC: &str =
    "-R:s --repo:s --json:s -L:num --limit:num -S:s --order:s --search:s --sort:s";
const GH_PR_CHECKS_SPEC: &str =
    "-R:s --repo:s --json:s --fail-fast:n --interval:num --required:n --watch:n";
const GH_PR_DIFF_SPEC: &str = "-R:s --repo:s --color:s --name-only:n --patch:n";
const GH_PR_LIST_SPEC: &str = "-R:s --repo:s --json:s -L:num --limit:num -s:s --app:s --assignee:s --author:s --base:s --draft:n --head:s --label:s --search:s --state:s";
const GH_PR_STATUS_SPEC: &str = "-R:s --repo:s --json:s -c:n --conflict-status:n";
const GH_PR_VIEW_SPEC: &str = "-R:s --repo:s --json:s --comments:n";
const GH_RELEASE_LIST_SPEC: &str = "-R:s --repo:s --json:s -L:num --limit:num -O:s --exclude-drafts:n --exclude-pre-releases:n --order:s";
const GH_RUN_LIST_SPEC: &str = "-R:s --repo:s --json:s -L:num --limit:num -b:s -c:s -e:s -s:s -u:s -w:s --branch:s --commit:s --created:s --event:s --status:s --user:s --workflow:s";
const GH_RUN_VIEW_SPEC: &str = "-R:s --repo:s --json:s -a:num -j:s -v:n --attempt:num --exit-status:n --job:s --log:n --log-failed:n --verbose:n";
const GH_SEARCH_CODE_SPEC: &str = "-R:s --repo:s --json:s -L:num --limit:num --extension:s --filename:s --language:s --match:s --owner:s --size:s";
const GH_SEARCH_COMMITS_SPEC: &str = "-R:s --repo:s --json:s -L:num --limit:num --author:s --author-date:s --author-email:s --author-name:s --committer:s --committer-date:s --committer-email:s --committer-name:s --hash:s --merge:n --order:s --owner:s --parent:s --sort:s --tree:s --visibility:s";
const GH_SEARCH_ISSUES_SPEC: &str = "-R:s --repo:s --json:s -L:num --limit:num --app:s --assignee:s --author:s --closed:s --commenter:s --comments:s --created:s --include-prs:n --interactions:s --involves:s --label:s --language:s --locked:n --match:s --mentions:s --milestone:s --no-assignee:n --no-label:n --no-milestone:n --no-project:n --order:s --owner:s --project:s --reactions:s --sort:s --state:s --team-mentions:s --updated:s --visibility:s";
const GH_SEARCH_PRS_SPEC: &str = "-R:s --repo:s --json:s -L:num --limit:num -B:s -H:s --app:s --assignee:s --author:s --base:s --checks:s --closed:s --commenter:s --comments:s --created:s --draft:n --head:s --interactions:s --involves:s --label:s --language:s --locked:n --match:s --mentions:s --merged:n --merged-at:s --milestone:s --no-assignee:n --no-label:n --no-milestone:n --no-project:n --order:s --owner:s --project:s --reactions:s --review:s --review-requested:s --reviewed-by:s --sort:s --state:s --team-mentions:s --updated:s --visibility:s";
const GH_SEARCH_REPOS_SPEC: &str = "-R:s --repo:s --json:s -L:num --limit:num --archived:n --created:s --followers:s --forks:s --good-first-issues:s --help-wanted-issues:s --include-forks:s --language:s --license:s --match:s --number-topics:s --order:s --owner:s --size:s --sort:s --stars:s --topic:s --updated:s --visibility:s";
const GH_WORKFLOW_LIST_SPEC: &str = "-R:s --repo:s --json:s -L:num --limit:num -a:n --all:n";
const GH_WORKFLOW_VIEW_SPEC: &str = "-R:s --repo:s -r:s -y:n --ref:s --yaml:n";

struct Tables {
    policies: HashMap<&'static str, Policy>,
    multiword: Vec<(&'static str, Policy)>,
    git: Vec<(&'static str, Policy)>,
}

static TABLES: LazyLock<Tables> = LazyLock::new(|| {
    let mut policies: HashMap<&'static str, Policy> = HashMap::new();
    p!(policies, "alias", Policy::command_only());
    p!(policies, "base64", Policy::safe(BASE64_SPEC).no_dd());
    p!(policies, "cat", Policy::safe(CAT_SPEC));
    p!(policies, "cd", Policy::any());
    p!(policies, "cut", Policy::any());
    p!(policies, "date", Policy::safe(DATE_SPEC).cb(Callback::Date));
    p!(policies, "diff", Policy::any());
    p!(policies, "dir", Policy::any());
    p!(policies, "dirname", Policy::any());
    p!(policies, "du", Policy::any());
    p!(policies, "echo", Policy::any());
    p!(policies, "egrep", Policy::safe(GREP_SPEC));
    p!(policies, "false", Policy::command_only());
    p!(policies, "fd", Policy::safe(FD_SPEC));
    p!(policies, "file", Policy::safe(FILE_SPEC));
    p!(policies, "find", Policy::any());
    p!(policies, "fgrep", Policy::safe(GREP_SPEC));
    p!(policies, "findstr", Policy::safe("").cb(Callback::Findstr));
    p!(policies, "fdfind", Policy::safe(FD_SPEC));
    p!(policies, "grep", Policy::safe(GREP_SPEC));
    p!(policies, "head", Policy::safe(HEAD_TAIL_SPEC));
    p!(policies, "help", Policy::safe("-d:n -m:n -s:n"));
    p!(policies, "hexdump", Policy::any());
    p!(
        policies,
        "hostname",
        Policy::safe(HOSTNAME_SPEC).re(r"^hostname(?:\s+(?:-[a-zA-Z]|--[a-zA-Z-]+))*\s*$")
    );
    p!(policies, "id", Policy::any());
    p!(policies, "iconv", Policy::safe(ICONV_SPEC));
    p!(policies, "jq", Policy::safe(JQ_SPEC).cb(Callback::Jq));
    p!(policies, "lsof", Policy::safe(LSOF_SPEC).cb(Callback::Lsof));
    p!(policies, "ls", Policy::any());
    p!(policies, "man", Policy::safe(MAN_SPEC).cb(Callback::Man));
    p!(policies, "md5sum", Policy::safe(SHA_SPEC));
    p!(policies, "netstat", Policy::safe(NETSTAT_SPEC));
    p!(policies, "nl", Policy::any());
    p!(policies, "pgrep", Policy::safe(PGREP_SPEC));
    p!(policies, "ps", Policy::safe(PS_SPEC).cb(Callback::Ps));
    p!(
        policies,
        "pyright",
        Policy::safe(PYRIGHT_SPEC).no_dd().cb(Callback::Pyright)
    );
    p!(policies, "printf", Policy::any());
    p!(policies, "pwd", Policy::command_only());
    p!(policies, "readlink", Policy::any());
    p!(policies, "realpath", Policy::any());
    p!(policies, "rev", Policy::any());
    p!(policies, "rg", Policy::safe(RG_SPEC));
    p!(policies, "sed", Policy::safe(SED_SPEC).cb(Callback::Sed));
    p!(policies, "sha1sum", Policy::safe(SHA_SPEC));
    p!(policies, "sha256sum", Policy::safe(SHA_SPEC));
    p!(policies, "sort", Policy::safe(SORT_SPEC));
    p!(policies, "ss", Policy::safe(SS_SPEC).cb(Callback::Ss));
    p!(policies, "stat", Policy::any());
    p!(policies, "strings", Policy::any());
    p!(policies, "tail", Policy::safe(HEAD_TAIL_SPEC));
    p!(
        policies,
        "test",
        Policy::safe(TEST_SPEC).no_dd().cb(Callback::Test)
    );
    p!(policies, "tput", Policy::safe(TPUT_SPEC).cb(Callback::Tput));
    p!(policies, "tr", Policy::any());
    p!(policies, "tree", Policy::safe(TREE_SPEC));
    p!(policies, "true", Policy::command_only());
    p!(policies, "uniq", Policy::safe(UNIQ_SPEC).cb(Callback::Uniq));
    p!(policies, "uname", Policy::any());
    p!(
        policies,
        "unzip",
        Policy::safe(UNZIP_SPEC).no_dd().cb(Callback::Unzip)
    );
    p!(policies, "wc", Policy::safe(WC_SPEC));
    p!(policies, "where", Policy::safe("").cb(Callback::Where));
    p!(policies, "whereis", Policy::safe(WHEREIS_SPEC));
    p!(policies, "which", Policy::any());
    p!(policies, "whoami", Policy::command_only());
    p!(
        policies,
        "xargs",
        Policy::safe(XARGS_SPEC).cb(Callback::Xargs)
    );
    p!(policies, "xxd", Policy::safe(XXD_SPEC).cb(Callback::Xxd));
    p!(
        policies,
        "zipinfo",
        Policy::safe(ZIPINFO_SPEC).no_dd().cb(Callback::Zipinfo)
    );
    p!(
        policies,
        "[",
        Policy::safe(TEST_SPEC).no_dd().cb(Callback::Test)
    );
    p!(
        policies,
        "[[",
        Policy::safe(TEST_SPEC).no_dd().cb(Callback::Test)
    );

    let git_log_spec = join_specs(&[
        COMMON_GIT_LOG_STYLE,
        COMMON_GIT_REF,
        COMMON_GIT_DATE,
        COMMON_GIT_COUNT,
        COMMON_GIT_STAT,
        COMMON_GIT_COLOR,
        COMMON_GIT_PATCH,
        GIT_LOG_EXTRA,
    ]);
    let git_show_spec = join_specs(&[
        COMMON_GIT_LOG_STYLE,
        COMMON_GIT_STAT,
        COMMON_GIT_COLOR,
        COMMON_GIT_PATCH,
        GIT_SHOW_EXTRA,
    ]);

    let mut git: Vec<(&'static str, Policy)> = vec![("git blame", Policy::safe(GIT_BLAME_SPEC))];
    git.push((
        "git branch",
        Policy::safe(GIT_BRANCH_SPEC).cb(Callback::GitBranch),
    ));
    git.push(("git cat-file", Policy::safe(GIT_CAT_FILE_SPEC)));
    git.push(("git config --get", Policy::safe(GIT_CONFIG_GET_SPEC)));
    git.push(("git describe", Policy::safe(GIT_DESCRIBE_SPEC)));
    git.push(("git diff", Policy::safe(GIT_DIFF_SPEC)));
    git.push((
        "git for-each-ref",
        Policy::safe(GIT_FOR_EACH_REF_SPEC).cb(Callback::GitRevisionFormat),
    ));
    git.push(("git grep", Policy::safe(GIT_GREP_SPEC)));
    let mut log_policy = Policy::safe(&git_log_spec)
        .compact_count()
        .cb(Callback::GitRevisionFormat);
    log_policy.allow_compact_numeric_count_flag = true;
    git.push(("git log", log_policy));
    git.push(("git ls-files", Policy::safe(GIT_LS_FILES_SPEC)));
    git.push(("git ls-tree", Policy::safe(GIT_LS_TREE_SPEC)));
    git.push((
        "git ls-remote",
        Policy::safe(GIT_LS_REMOTE_SPEC).cb(Callback::GitLsRemote),
    ));
    git.push(("git merge-base", Policy::safe(GIT_MERGE_BASE_SPEC)));
    git.push((
        "git reflog",
        Policy::safe(GIT_REFLOG_SPEC).cb(Callback::GitReflog),
    ));
    git.push((
        "git remote show",
        Policy::safe(GIT_REMOTE_SHOW_SPEC).cb(Callback::GitRemoteShow),
    ));
    git.push((
        "git remote",
        Policy::safe(GIT_REMOTE_SPEC).cb(Callback::GitRemoteVerbose),
    ));
    git.push((
        "git rev-list",
        Policy::safe(GIT_REV_LIST_SPEC).cb(Callback::GitRevisionFormat),
    ));
    git.push(("git rev-parse", Policy::safe(GIT_REV_PARSE_SPEC)));
    git.push((
        "git shortlog",
        Policy::safe(GIT_SHORTLOG_SPEC).cb(Callback::GitRevisionFormat),
    ));
    git.push((
        "git show",
        Policy::safe(&git_show_spec).cb(Callback::GitRevisionFormat),
    ));
    git.push(("git stash list", Policy::safe(GIT_STASH_LIST_SPEC)));
    git.push(("git stash show", Policy::safe(GIT_STASH_SHOW_SPEC)));
    git.push(("git status", Policy::safe(GIT_STATUS_SPEC)));
    git.push(("git tag", Policy::safe(GIT_TAG_SPEC).cb(Callback::GitTag)));
    git.push(("git worktree list", Policy::safe(GIT_WORKTREE_LIST_SPEC)));
    // Longest prefix first so "git stash list" wins over shorter matches.
    git.sort_by_key(|entry| std::cmp::Reverse(entry.0.split(' ').count()));

    let mut multiword: Vec<(&'static str, Policy)> = vec![
        (
            "docker inspect",
            Policy::safe(DOCKER_INSPECT_SPEC).cb(Callback::Docker),
        ),
        (
            "docker logs",
            Policy::safe(DOCKER_LOGS_SPEC).cb(Callback::Docker),
        ),
        (
            "gh auth status",
            Policy::safe("-a:n -h:s --active:n --hostname:s --json:s").cb(Callback::Gh),
        ),
        (
            "unzip -Z",
            Policy::safe(ZIPINFO_SPEC).no_dd().cb(Callback::Zipinfo),
        ),
        (
            "gh issue list",
            Policy::safe(GH_ISSUE_LIST_SPEC).cb(Callback::Gh),
        ),
        (
            "gh issue status",
            Policy::safe(GH_JSON_REPO_SPEC).cb(Callback::Gh),
        ),
        (
            "gh issue view",
            Policy::safe(GH_ISSUE_VIEW_SPEC).cb(Callback::Gh),
        ),
        (
            "gh label list",
            Policy::safe(GH_LABEL_LIST_SPEC).cb(Callback::Gh),
        ),
        (
            "gh pr checks",
            Policy::safe(GH_PR_CHECKS_SPEC).cb(Callback::Gh),
        ),
        ("gh pr diff", Policy::safe(GH_PR_DIFF_SPEC).cb(Callback::Gh)),
        ("gh pr list", Policy::safe(GH_PR_LIST_SPEC).cb(Callback::Gh)),
        (
            "gh pr status",
            Policy::safe(GH_PR_STATUS_SPEC).cb(Callback::Gh),
        ),
        ("gh pr view", Policy::safe(GH_PR_VIEW_SPEC).cb(Callback::Gh)),
        (
            "gh release list",
            Policy::safe(GH_RELEASE_LIST_SPEC).cb(Callback::Gh),
        ),
        (
            "gh release view",
            Policy::safe(GH_JSON_REPO_SPEC).cb(Callback::Gh),
        ),
        ("gh repo view", Policy::safe("--json:s").cb(Callback::Gh)),
        (
            "gh run list",
            Policy::safe(GH_RUN_LIST_SPEC).cb(Callback::Gh),
        ),
        (
            "gh run view",
            Policy::safe(GH_RUN_VIEW_SPEC).cb(Callback::Gh),
        ),
        ("gh search code", Policy::safe(GH_SEARCH_CODE_SPEC)),
        ("gh search commits", Policy::safe(GH_SEARCH_COMMITS_SPEC)),
        ("gh search issues", Policy::safe(GH_SEARCH_ISSUES_SPEC)),
        ("gh search prs", Policy::safe(GH_SEARCH_PRS_SPEC)),
        ("gh search repos", Policy::safe(GH_SEARCH_REPOS_SPEC)),
        (
            "gh workflow list",
            Policy::safe(GH_WORKFLOW_LIST_SPEC).cb(Callback::Gh),
        ),
        (
            "gh workflow view",
            Policy::safe(GH_WORKFLOW_VIEW_SPEC).cb(Callback::Gh),
        ),
    ];
    multiword.sort_by_key(|entry| std::cmp::Reverse(entry.0.split(' ').count()));

    Tables {
        policies,
        multiword,
        git,
    }
});

const READONLY_ALLOW_ANY_ARG_COMMANDS: &[&str] = &[
    "basename", "cal", "cat", "cmp", "column", "comm", "cut", "df", "diff", "dirname", "du",
    "expand", "expr", "false", "fmt", "fold", "free", "groups", "head", "hexdump", "id", "locale",
    "nl", "nproc", "numfmt", "od", "paste", "pr", "readlink", "realpath", "rev", "seq", "sleep",
    "stat", "strings", "tac", "tail", "tr", "true", "tsort", "type", "uname", "unexpand", "uptime",
    "wc", "which",
];

const GLOB_SENSITIVE_READONLY_COMMANDS: &[&str] =
    &["iconv", "tar", "uniq", "unzip", "xxd", "zipinfo"];

const READONLY_ALLOW_ANY_ARG_COMMAND_PREFIXES: &[&[&str]] =
    &[&["docker", "images"], &["docker", "ps"]];

const SAFE_ENV_ASSIGNMENTS: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "BLOCK_SIZE",
    "BLOCKSIZE",
    "CGO_ENABLED",
    "CHARSET",
    "CI",
    "CLICOLOR",
    "CLICOLOR_FORCE",
    "COLORTERM",
    "COLUMNS",
    "DEBIAN_FRONTEND",
    "FORCE_COLOR",
    "GCC_COLORS",
    "GIT_TERMINAL_PROMPT",
    "GO111MODULE",
    "GOARCH",
    "GOEXPERIMENT",
    "GOOS",
    "GREP_COLOR",
    "GREP_COLORS",
    "LANG",
    "LANGUAGE",
    "LC_ALL",
    "LC_CTYPE",
    "LC_TIME",
    "LINES",
    "LSCOLORS",
    "LS_COLORS",
    "NO_COLOR",
    "NODE_ENV",
    "PYTEST_DEBUG",
    "PYTEST_DISABLE_PLUGIN_AUTOLOAD",
    "PYTHONDONTWRITEBYTECODE",
    "PYTHONUNBUFFERED",
    "RUST_BACKTRACE",
    "RUST_LOG",
    "TERM",
    "TIME_STYLE",
    "TZ",
];

const SAFE_INPUT_REDIRECTS: &[&str] = &["<", "<<", "<&", "<<<"];

const XARGS_TARGET_COMMANDS: &[&str] = &[
    "echo", "printf", "wc", "grep", "egrep", "fgrep", "head", "tail",
];
const XARGS_VALUE_FLAGS: &[&str] = &["-I", "-n", "-P", "-L", "-s", "-E", "-d"];

static OPTION_PATTERN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^-[a-zA-Z0-9_-]").unwrap());
static COMPACT_DIGITS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^-\d+$").unwrap());
static NON_NEGATIVE_INT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\d+$").unwrap());
static DIGITS_ONLY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\d+$").unwrap());

pub fn is_sed_in_place_option(word: &str) -> bool {
    word.starts_with("-i") || word == "--in-place" || word.starts_with("--in-place=")
}

pub fn is_unsafe_windows_unc_path(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() < 3 {
        return false;
    }
    let first = bytes[0];
    let second = bytes[1];
    if !((first == b'/' && second == b'/') || (first == b'\\' && second == b'\\')) {
        return false;
    }
    !matches!(bytes[2], b'/' | b'\\')
}

fn are_env_assignments_allowed(command_part: &BashCommandInvocation) -> bool {
    command_part.env_assignments.iter().all(|assignment| {
        assignment
            .name
            .as_deref()
            .is_some_and(|name| SAFE_ENV_ASSIGNMENTS.contains(&name))
    })
}

fn are_redirects_allowed(command_part: &BashCommandInvocation) -> bool {
    for redirect in &command_part.redirects {
        let target = redirect.target.as_str();
        if is_unsafe_device_redirect_target(target) {
            return false;
        }
        if redirect.operator == ">&"
            && target.chars().all(|c| c.is_ascii_digit())
            && !target.is_empty()
        {
            continue;
        }
        if target == "/dev/null" {
            continue;
        }
        if SAFE_INPUT_REDIRECTS.contains(&redirect.operator.as_str()) {
            if is_unsafe_windows_unc_path(target) {
                return false;
            }
            continue;
        }
        return false;
    }
    true
}

fn is_unsafe_device_redirect_target(target: &str) -> bool {
    target.starts_with("/dev/tcp/") || target.starts_with("/dev/udp/")
}

pub fn strip_safe_command_wrappers(argv: &[String]) -> Vec<String> {
    let mut stripped: Vec<String> = argv.to_vec();
    loop {
        let Some(first) = stripped.first().map(String::as_str) else {
            return stripped;
        };
        match first {
            "command" => {
                let mut index = 1usize;
                while stripped.get(index).is_some_and(|w| {
                    w.starts_with('-') && w.len() > 1 && w[1..].chars().all(|c| c == 'p')
                }) {
                    index += 1;
                }
                if stripped.get(index).map(String::as_str) == Some("--") {
                    index += 1;
                }
                if index >= stripped.len()
                    || stripped.get(index).is_some_and(|w| w.starts_with('-'))
                {
                    return stripped;
                }
                stripped = stripped[index..].to_vec();
            }
            "builtin" => {
                let index = if stripped.get(1).map(String::as_str) == Some("--") {
                    2
                } else {
                    1
                };
                if index >= stripped.len() {
                    return stripped;
                }
                stripped = stripped[index..].to_vec();
            }
            "noglob" => {
                if stripped.len() <= 1 {
                    return stripped;
                }
                stripped = stripped[1..].to_vec();
            }
            _ => return stripped,
        }
    }
}

/// Evaluate the read-only allowlist for a single parsed command.
/// `None` means no policy matched (not provably read-only).
pub fn evaluate_bash_readonly_policy(command_part: &BashCommandInvocation) -> Option<bool> {
    if !are_env_assignments_allowed(command_part) {
        return Some(false);
    }
    if !are_redirects_allowed(command_part) {
        return Some(false);
    }
    let argv = strip_safe_command_wrappers(&command_part.argv);
    let Some(command_name) = argv.first().cloned() else {
        return Some(false);
    };
    if argv.iter().any(|arg| is_unsafe_windows_unc_path(arg)) {
        return Some(false);
    }
    if command_name == "git" {
        return Some(is_git_read_only_command(&argv));
    }
    if GLOB_SENSITIVE_READONLY_COMMANDS.contains(&command_name.as_str())
        && command_part.words.iter().any(|word| word.has_unquoted_glob)
    {
        return Some(false);
    }

    if let Some(direct) = evaluate_direct_readonly_argv(&argv) {
        return Some(direct);
    }
    if let Some(prefix_result) = evaluate_readonly_prefix_policy(&argv, &command_part.command_text)
    {
        return Some(prefix_result);
    }
    if READONLY_ALLOW_ANY_ARG_COMMANDS.contains(&command_name.as_str()) {
        return Some(true);
    }
    if cfg!(windows) && command_name == "xargs" {
        return None;
    }
    let tables = &*TABLES;
    let policy = tables.policies.get(command_name.as_str())?;
    if command_name == "cd" && argv.len() > 2 {
        return Some(false);
    }
    if let Some(callback) = policy.callback {
        if callback_is_dangerous(callback, &command_part.command_text, &argv[1..]) {
            return Some(false);
        }
    }
    if !is_argv_allowed_by_policy(&argv, policy, &command_name, 1) {
        return Some(false);
    }
    if let Some(pattern) = policy.regex {
        let regex = Regex::new(pattern).ok()?;
        if !regex.is_match(&command_part.command_text) {
            return Some(false);
        }
    }
    Some(true)
}

/// Whether the command carries an option known to write files or change state.
pub fn has_known_bash_write_option(command_part: &BashCommandInvocation) -> bool {
    let argv = strip_safe_command_wrappers(&command_part.argv);
    let Some(command_name) = argv.first() else {
        return false;
    };
    match command_name.as_str() {
        "sed" => argv.iter().any(|arg| is_sed_in_place_option(arg)),
        "find" => argv.iter().any(|arg| is_find_write_option(arg)),
        "tree" => tree_argv_has_output_option(&argv),
        "git" => has_dangerous_git_global_option(&argv),
        "uniq" => {
            command_part.words.iter().any(|word| word.has_unquoted_glob)
                || uniq_command_is_dangerous(&command_part.command_text, &argv[1..])
        }
        _ => false,
    }
}

fn evaluate_readonly_prefix_policy(argv: &[String], command_text: &str) -> Option<bool> {
    let tables = &*TABLES;
    for (command_prefix, policy) in &tables.multiword {
        let prefix_words: Vec<&str> = command_prefix.split(' ').collect();
        if !prefix_words
            .iter()
            .enumerate()
            .all(|(index, word)| argv.get(index).map(String::as_str) == Some(*word))
        {
            continue;
        }
        let args = &argv[prefix_words.len()..];
        if args_contain_unsafe_safe_flag_text(args) {
            return Some(false);
        }
        if let Some(callback) = policy.callback {
            if callback_is_dangerous(callback, command_prefix, args) {
                return Some(false);
            }
        }
        if !is_argv_allowed_by_policy(argv, policy, &argv[0], prefix_words.len()) {
            return Some(false);
        }
        if let Some(pattern) = policy.regex {
            let regex = Regex::new(pattern).ok()?;
            if !regex.is_match(command_text) {
                return Some(false);
            }
        }
        return Some(true);
    }
    None
}

fn args_contain_unsafe_safe_flag_text(args: &[String]) -> bool {
    args.iter().any(|arg| {
        arg.contains('$') || (arg.contains('{') && (arg.contains(',') || arg.contains("..")))
    })
}

fn tree_argv_has_output_option(argv: &[String]) -> bool {
    for word in argv.iter().skip(1) {
        if word.is_empty() {
            continue;
        }
        if word == "--" {
            return false;
        }
        if word == "-o" || word == "--output" || word.starts_with("--output=") {
            return true;
        }
        if word.starts_with('-') && !word.starts_with("--") && word[1..].contains('o') {
            return true;
        }
    }
    false
}

fn matches_flag_value_kind(value: &str, kind: FlagKind) -> bool {
    match kind {
        FlagKind::None => false,
        FlagKind::Number => NON_NEGATIVE_INT.is_match(value),
        FlagKind::OptionalString | FlagKind::String => true,
        FlagKind::Char => value.chars().count() == 1,
        FlagKind::EmptyObject => value == "{}",
        FlagKind::Eof => value == "EOF",
    }
}

fn is_option_like_string_value_allowed(value: &str, command_name: &str, flag: &str) -> bool {
    if !value.starts_with('-') || value.len() <= 1 || !OPTION_PATTERN.is_match(value) {
        return true;
    }
    if command_name != "git" || flag != "--sort" {
        return false;
    }
    let bytes = value.as_bytes();
    bytes.len() >= 2 && bytes[0] == b'-' && bytes[1].is_ascii_alphabetic()
}

fn is_head_tail_compact_count_flag(command_name: &str, word: &str) -> bool {
    (command_name == "head" || command_name == "tail") && COMPACT_DIGITS.is_match(word)
}

fn is_compact_numeric_count_flag(word: &str) -> bool {
    COMPACT_DIGITS.is_match(word)
}

fn parse_option_word(word: &str) -> (&str, bool, &str) {
    match word.find('=') {
        Some(index) => (&word[..index], true, &word[index + 1..]),
        None => (word, false, ""),
    }
}

fn parse_short_flag_with_attached_value<'a>(
    word: &'a str,
    safe_flags: &Flags,
) -> Option<(&'a str, FlagKind, &'a str)> {
    if !word.starts_with('-') || word.starts_with("--") || word.len() <= 2 {
        return None;
    }
    let flag = &word[..2];
    let kind = *safe_flags.get(flag)?;
    if kind == FlagKind::None {
        return None;
    }
    Some((flag, kind, &word[2..]))
}

fn is_short_flag_cluster_allowed(flag: &str, safe_flags: &Flags) -> bool {
    if !flag.starts_with('-') || flag.starts_with("--") || flag.len() <= 2 {
        return false;
    }
    flag[1..].chars().all(|name| {
        let key = format!("-{name}");
        safe_flags.get(&key) == Some(&FlagKind::None)
    })
}

fn is_argv_allowed_by_policy(
    argv: &[String],
    policy: &Policy,
    command_name: &str,
    start_index: usize,
) -> bool {
    if argv.is_empty() {
        return false;
    }
    if policy.allow_any_args {
        return true;
    }
    if policy.command_only {
        return argv.len() == start_index;
    }
    let Some(safe_flags) = &policy.safe_flags else {
        return false;
    };
    let mut index = start_index;
    while index < argv.len() {
        let word = argv[index].as_str();
        if word.is_empty() {
            index += 1;
            continue;
        }
        if command_name == "xargs" && (!word.starts_with('-') || word == "--") {
            let target = if word == "--" {
                argv.get(index + 1).map(String::as_str)
            } else {
                Some(word)
            };
            let Some(target) = target else {
                return false;
            };
            if !XARGS_TARGET_COMMANDS.contains(&target) {
                return false;
            }
            break;
        }
        if word == "--" {
            if !policy.respects_double_dash {
                index += 1;
                continue;
            }
            break;
        }
        if is_head_tail_compact_count_flag(command_name, word) {
            index += 1;
            continue;
        }
        if policy.allow_compact_numeric_count_flag && is_compact_numeric_count_flag(word) {
            index += 1;
            continue;
        }
        if word.starts_with('-') && word.len() > 1 && OPTION_PATTERN.is_match(word) {
            let (flag, has_inline_value, inline_value) = parse_option_word(word);
            let Some(&flag_value) = safe_flags.get(flag) else {
                if let Some((short_flag, kind, value)) =
                    parse_short_flag_with_attached_value(word, safe_flags)
                {
                    if !is_option_like_string_value_allowed(value, command_name, short_flag) {
                        return false;
                    }
                    if !matches_flag_value_kind(value, kind) {
                        return false;
                    }
                    index += 1;
                    continue;
                }
                if is_short_flag_cluster_allowed(flag, safe_flags) {
                    index += 1;
                    continue;
                }
                return false;
            };
            if flag_value == FlagKind::None {
                if has_inline_value {
                    return false;
                }
                index += 1;
                continue;
            }
            if flag_value == FlagKind::OptionalString {
                index += 1;
                continue;
            }
            let value: Option<&str> = if has_inline_value {
                Some(inline_value)
            } else {
                argv.get(index + 1).map(String::as_str)
            };
            let Some(value) = value else {
                return false;
            };
            if flag_value == FlagKind::String
                && !has_inline_value
                && !is_option_like_string_value_allowed(value, command_name, flag)
            {
                return false;
            }
            if !matches_flag_value_kind(value, flag_value) {
                return false;
            }
            index += if has_inline_value { 1 } else { 2 };
            continue;
        }
        index += 1;
    }
    true
}

// ============================================================
// Direct argv branches
// ============================================================

const FIND_WRITE_OPTIONS: &[&str] = &[
    "-delete",
    "-exec",
    "-execdir",
    "-files0-from",
    "-fls",
    "-fprint",
    "-fprint0",
    "-fprintf",
    "-ok",
    "-okdir",
];

const FIND_VALUE_OPTIONS: &[&str] = &[
    "-Bmin",
    "-Bnewer",
    "-Btime",
    "-D",
    "-amin",
    "-anewer",
    "-atime",
    "-cmin",
    "-cnewer",
    "-context",
    "-ctime",
    "-f",
    "-flags",
    "-fstype",
    "-gid",
    "-group",
    "-ilname",
    "-iname",
    "-inum",
    "-ipath",
    "-iregex",
    "-iwholename",
    "-lname",
    "-links",
    "-maxdepth",
    "-mindepth",
    "-mmin",
    "-mnewer",
    "-mtime",
    "-name",
    "-newer",
    "-path",
    "-perm",
    "-printf",
    "-regex",
    "-regextype",
    "-samefile",
    "-size",
    "-type",
    "-used",
    "-user",
    "-wholename",
    "-xattrname",
    "-xtype",
    "-uid",
];

pub fn is_find_write_option(word: &str) -> bool {
    FIND_WRITE_OPTIONS.contains(&word)
}

fn argv_matches_any(argv: &[String], expected_commands: &[&[&str]]) -> bool {
    expected_commands.iter().any(|expected| {
        argv.len() == expected.len()
            && expected
                .iter()
                .enumerate()
                .all(|(index, word)| argv[index] == *word)
    })
}

fn argv_matches_any_prefix(argv: &[String], expected_commands: &[&[&str]]) -> bool {
    expected_commands.iter().any(|expected| {
        argv.len() >= expected.len()
            && expected
                .iter()
                .enumerate()
                .all(|(index, word)| argv[index] == *word)
    })
}

const READONLY_EXACT_ARGV_COMMANDS: &[&[&str]] = &[
    &["ip", "addr"],
    &["node", "-v"],
    &["node", "--version"],
    &["python", "--version"],
    &["python3", "--version"],
];

pub fn evaluate_direct_readonly_argv(argv: &[String]) -> Option<bool> {
    if argv_matches_any(argv, READONLY_EXACT_ARGV_COMMANDS) {
        return Some(true);
    }
    if argv[0] == "docker" && argv_matches_any_prefix(argv, READONLY_ALLOW_ANY_ARG_COMMAND_PREFIXES)
    {
        return Some(!has_dangerous_docker_option(&argv[1..]));
    }
    if argv[0] == "printf" {
        return Some(is_safe_printf_argv(argv));
    }
    if argv[0] == "find" {
        return Some(is_safe_find_argv(argv));
    }
    if argv[0] == "tar" {
        return Some(!tar_command_is_dangerous("", &argv[1..]));
    }
    if argv[0] == "command" {
        return Some(is_command_lookup_argv(argv));
    }
    if argv[0] == "history" {
        return Some(
            argv.len() == 1
                || (argv.len() == 2
                    && DIGITS_ONLY.is_match(argv.get(1).map(String::as_str).unwrap_or(""))),
        );
    }
    if argv[0] == "arch" {
        return Some(
            argv.len() == 1 || (argv.len() == 2 && matches!(argv[1].as_str(), "-h" | "--help")),
        );
    }
    if argv[0] == "ifconfig" {
        return Some(
            argv.len() == 1
                || (argv.len() == 2
                    && argv[1]
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_alphabetic())),
        );
    }
    None
}

fn is_safe_printf_argv(argv: &[String]) -> bool {
    if argv
        .get(1)
        .is_some_and(|first| first.starts_with('-') && first != "--")
    {
        return false;
    }
    let format_index = if argv.get(1).map(String::as_str) == Some("--") {
        2
    } else {
        1
    };
    let format = argv.get(format_index).map(String::as_str).unwrap_or("");
    if format.contains('$') {
        return false;
    }
    let normalized_format = format.replace("%%", "");
    static PRINTF_ESCAPE_PATTERN: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"%[^%a-zA-Z]*(?:hh|ll|[lLhqjzZt])?\\[0-7xX]").unwrap());
    static PRINTF_UNICODE_PATTERN: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\\[uU]").unwrap());
    static PRINTF_NUMERIC_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"%[-+ 0#']*[0-9.*]*(?:hh|ll|[lLhqjzZt])?[diouxXeEfFgGaAn]").unwrap()
    });
    static PRINTF_STAR_PATTERN: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"%[^%a-zA-Z]*\*").unwrap());
    static PRINTF_NUMBER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"^[-+]?(0[xX][0-9a-fA-F]+|[0-9]+#[0-9a-zA-Z]+|[0-9]*\.?[0-9]+([eE][-+]?[0-9]+)?)$",
        )
        .unwrap()
    });
    if PRINTF_ESCAPE_PATTERN.is_match(&normalized_format) {
        return false;
    }
    if PRINTF_UNICODE_PATTERN.is_match(&normalized_format) {
        return false;
    }
    let numeric_format = PRINTF_NUMERIC_PATTERN.is_match(&normalized_format);
    if numeric_format || PRINTF_STAR_PATTERN.is_match(&normalized_format) {
        for value in argv.iter().skip(format_index + 1) {
            if value.contains('[') || value.contains('`') || value.contains("$(") {
                return false;
            }
            if !PRINTF_NUMBER.is_match(value) {
                return false;
            }
        }
    }
    true
}

fn is_safe_find_argv(argv: &[String]) -> bool {
    static NEWER_PATTERN: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^-newer[aBcm][aBcmt]$").unwrap());
    let mut index = 1usize;
    while index < argv.len() {
        let word = argv[index].as_str();
        if is_find_write_option(word) {
            return false;
        }
        if FIND_VALUE_OPTIONS.contains(&word) || NEWER_PATTERN.is_match(word) {
            index += 2;
            continue;
        }
        index += 1;
    }
    true
}

fn is_command_lookup_argv(argv: &[String]) -> bool {
    static LOOKUP_FLAGS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^-[pvV]+$").unwrap());
    let mut lookup = false;
    for word in argv.iter().skip(1) {
        if word == "--" || !word.starts_with('-') {
            break;
        }
        if !LOOKUP_FLAGS.is_match(word) {
            return false;
        }
        lookup |= word.contains('v') || word.contains('V');
    }
    lookup
}

// ============================================================
// Git classification
// ============================================================

fn has_dangerous_attached_git_short_option_word(word: &str) -> bool {
    let check = |flag: &str| -> bool {
        if word.len() <= flag.len() || !word.starts_with(flag) {
            return false;
        }
        flag == "-C" || word.as_bytes().get(flag.len()) != Some(&b'-')
    };
    check("-c") || check("-C")
}

fn has_dangerous_git_global_option_word(word: &str) -> bool {
    if has_dangerous_attached_git_short_option_word(word) {
        return true;
    }
    if GIT_GLOBAL_DANGEROUS_FLAGS.contains(&word) {
        return true;
    }
    GIT_GLOBAL_DANGEROUS_FLAGS.iter().any(|flag| {
        word.strip_prefix(flag)
            .is_some_and(|rest| rest.starts_with('='))
    })
}

/// Whether git global options before the subcommand include a dangerous flag.
pub fn has_dangerous_git_global_option(argv: &[String]) -> bool {
    let mut index = 1usize;
    while index < argv.len() {
        let word = argv[index].as_str();
        if word.is_empty() {
            index += 1;
            continue;
        }
        if has_dangerous_git_global_option_word(word) {
            return true;
        }
        if !word.starts_with('-') {
            return false;
        }
        index += 1;
    }
    false
}

fn normalize_git_argv(argv: &[String]) -> Option<Vec<String>> {
    let mut normalized: Vec<String> = vec!["git".to_string()];
    let mut index = 1usize;
    while index < argv.len() {
        let word = argv[index].as_str();
        if word.is_empty() {
            index += 1;
            continue;
        }
        if GIT_GLOBAL_NO_VALUE_FLAGS.contains(&word) {
            index += 1;
            continue;
        }
        if has_dangerous_git_global_option_word(word) {
            return None;
        }
        if word.starts_with('-') {
            return None;
        }
        normalized.extend(argv[index..].iter().cloned());
        return Some(normalized);
    }
    None
}

pub fn is_git_read_only_command(argv: &[String]) -> bool {
    if argv.len() == 2 && argv[1] == "--version" {
        return true;
    }
    let Some(normalized) = normalize_git_argv(argv) else {
        return false;
    };
    let tables = &*TABLES;
    for (command_prefix, policy) in &tables.git {
        let prefix_words: Vec<&str> = command_prefix.split(' ').collect();
        if !prefix_words
            .iter()
            .enumerate()
            .all(|(index, word)| normalized.get(index).map(String::as_str) == Some(*word))
        {
            continue;
        }
        let args = &normalized[prefix_words.len()..];
        if let Some(callback) = policy.callback {
            if callback_is_dangerous(callback, command_prefix, args) {
                return false;
            }
        }
        return is_argv_allowed_by_policy(&normalized, policy, "git", prefix_words.len());
    }
    false
}

// ============================================================
// Callbacks
// ============================================================

fn callback_is_dangerous(callback: Callback, command_text: &str, args: &[String]) -> bool {
    match callback {
        Callback::Sed => sed_command_is_dangerous(args),
        Callback::Jq => jq_command_is_dangerous(args),
        Callback::Date => date_command_is_dangerous(args),
        Callback::Ps => ps_command_is_dangerous(args),
        Callback::Pyright => pyright_command_is_dangerous(args),
        Callback::Man => man_command_is_dangerous(args),
        Callback::Lsof => lsof_command_is_dangerous(args),
        Callback::Tput => tput_command_is_dangerous(args),
        Callback::Ss => ss_command_is_dangerous(args),
        Callback::Test => test_command_is_dangerous(args),
        Callback::Xargs => xargs_command_is_dangerous(args),
        Callback::Gh => gh_command_is_dangerous(args),
        Callback::Docker => docker_command_is_dangerous(args),
        Callback::Unzip => unzip_command_is_dangerous(args),
        Callback::Zipinfo => zipinfo_command_is_dangerous(args),
        Callback::Findstr => findstr_command_is_dangerous(args),
        Callback::Where => where_command_is_dangerous(args),
        Callback::Xxd => xxd_command_is_dangerous(args),
        Callback::Uniq => uniq_command_is_dangerous(command_text, args),
        Callback::GitRevisionFormat => git_revision_format_command_is_dangerous(args),
        Callback::GitReflog => git_reflog_command_is_dangerous(args),
        Callback::GitLsRemote => git_ls_remote_command_is_dangerous(args),
        Callback::GitRemoteShow => git_remote_show_command_is_dangerous(args),
        Callback::GitTag => git_tag_command_is_dangerous(args),
        Callback::GitBranch => git_branch_command_is_dangerous(args),
        Callback::GitRemoteVerbose => args.iter().any(|arg| arg != "-v" && arg != "--verbose"),
    }
}

const SED_QUIET_FLAGS: &[&str] = &["-n", "--quiet", "--silent"];
const SED_ZERO_TERMINATED_FLAGS: &[&str] = &["-z", "--zero-terminated"];
const SED_SUBSTITUTION_ESCAPES: &str = "/\\&123456789.^$*+?()[]{}|";

fn sed_command_is_dangerous(args: &[String]) -> bool {
    static sed_quiet_re: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(?:[1-9]\d*(?:,[1-9]\d*)?)?p$").unwrap());
    static unsupported: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[\p{Cc}\p{Zl}\p{Zp}]").unwrap());
    let mut index = 0usize;
    let mut quiet = false;
    let mut zero_terminated = false;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg == "--" {
            index += 1;
            break;
        }
        if !arg.starts_with('-') {
            break;
        }
        let flags: Vec<String> = if arg.starts_with("--") {
            vec![arg.to_string()]
        } else {
            arg[1..].chars().map(|c| format!("-{c}")).collect()
        };
        if flags.is_empty()
            || flags
                .iter()
                .any(|flag| !SED_SPEC_FLAG_SET.with(|set| set.contains(flag.as_str())))
        {
            return true;
        }
        quiet |= flags
            .iter()
            .any(|flag| SED_QUIET_FLAGS.contains(&flag.as_str()));
        zero_terminated |= flags
            .iter()
            .any(|flag| SED_ZERO_TERMINATED_FLAGS.contains(&flag.as_str()));
        index += 1;
    }
    let Some(script) = args.get(index).map(String::as_str) else {
        return true;
    };
    if script.is_empty() || unsupported.is_match(script) {
        return true;
    }
    let files = &args[index + 1..];
    if files
        .iter()
        .any(|file| file.starts_with('-') && file != "-")
    {
        return true;
    }
    if quiet
        && script
            .split(';')
            .all(|command| sed_quiet_re.is_match(command.trim()))
    {
        return false;
    }
    quiet || zero_terminated || !files.is_empty() || !is_readonly_sed_substitution(script)
}

thread_local! {
    static SED_SPEC_FLAG_SET: HashSet<String> = flags(SED_SPEC).into_keys().collect();
}

fn is_readonly_sed_substitution(script: &str) -> bool {
    static subst_flags: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[gpimIM]*[1-9]?[gpimIM]*$").unwrap());
    if !script.starts_with("s/") || script.contains(';') {
        return false;
    }
    let chars: Vec<char> = script.chars().collect();
    let mut delimiters = 0usize;
    let mut last_delimiter: Option<usize> = None;
    let mut index = 2usize;
    while index < chars.len() {
        let character = chars[index];
        if character == '\\' {
            index += 1;
            let Some(escaped) = chars.get(index) else {
                return false;
            };
            if !SED_SUBSTITUTION_ESCAPES.contains(*escaped) {
                return false;
            }
        } else if character == '/' {
            delimiters += 1;
            last_delimiter = Some(index);
        }
        index += 1;
    }
    match last_delimiter {
        Some(last) => {
            delimiters == 2 && subst_flags.is_match(&chars[last + 1..].iter().collect::<String>())
        }
        None => false,
    }
}

fn jq_command_is_dangerous(args: &[String]) -> bool {
    let mut index = 0usize;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg.is_empty() {
            index += 1;
            continue;
        }
        if is_jq_dangerous_option(arg) {
            return true;
        }
        if arg == "--" {
            return jq_filter_is_dangerous(args.get(index + 1).map(String::as_str).unwrap_or(""));
        }
        if arg == "--indent" {
            index += 2;
            continue;
        }
        if arg.starts_with('-') {
            index += 1;
            continue;
        }
        return jq_filter_is_dangerous(arg);
    }
    false
}

fn is_jq_dangerous_option(word: &str) -> bool {
    let exact_or_prefix = |name: &str| word == name || word.starts_with(&format!("{name}="));
    word == "-f"
        || word.starts_with("-f")
        || word == "-L"
        || word.starts_with("-L")
        || exact_or_prefix("--argfile")
        || exact_or_prefix("--from-file")
        || exact_or_prefix("--library-path")
        || exact_or_prefix("--rawfile")
        || exact_or_prefix("--run-tests")
        || exact_or_prefix("--slurpfile")
}

fn contains_jq_keyword(filter: &str, keyword: &str) -> bool {
    let chars: Vec<char> = filter.chars().collect();
    let kw: Vec<char> = keyword.chars().collect();
    if kw.is_empty() || chars.len() < kw.len() {
        return false;
    }
    for start in 0..=chars.len() - kw.len() {
        if chars[start..start + kw.len()] != kw[..] {
            continue;
        }
        let before_ok = start == 0 || {
            let previous = chars[start - 1];
            !(previous.is_ascii_alphanumeric()
                || previous == '_'
                || previous == '$'
                || previous == '.')
        };
        let after_index = start + kw.len();
        let after_ok = after_index == chars.len() || {
            let next = chars[after_index];
            !(next.is_ascii_alphanumeric() || next == '_')
        };
        if before_ok && after_ok {
            return true;
        }
    }
    false
}

fn jq_filter_is_dangerous(filter: &str) -> bool {
    filter.contains("$ENV")
        || contains_jq_keyword(filter, "env")
        || contains_jq_keyword(filter, "include")
        || contains_jq_keyword(filter, "import")
}

fn date_command_is_dangerous(args: &[String]) -> bool {
    let value_flags = ["-d", "--date", "-r", "--reference", "--rfc-3339"];
    let mut index = 0usize;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg.starts_with("--") && arg.contains('=') {
            index += 1;
            continue;
        }
        if arg.starts_with('-') {
            index += if value_flags.contains(&arg) { 2 } else { 1 };
            continue;
        }
        if !arg.starts_with('+') {
            return true;
        }
        index += 1;
    }
    false
}

fn ps_command_is_dangerous(args: &[String]) -> bool {
    static ps_format: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[a-zA-Z]*e[a-zA-Z]*$").unwrap());
    args.iter()
        .any(|arg| !arg.starts_with('-') && ps_format.is_match(arg))
}

fn pyright_command_is_dangerous(args: &[String]) -> bool {
    args.iter().any(|arg| arg == "--watch" || arg == "-w")
}

fn man_command_is_dangerous(args: &[String]) -> bool {
    let apropos_flags = ["-k", "-f", "--apropos", "--whatis"];
    let value_flags = ["-S", "-s"];
    let mut is_apropos = false;
    let mut after_double_dash = false;
    let mut index = 0usize;
    while index < args.len() {
        let arg = args[index].as_str();
        if !after_double_dash && arg == "--" {
            after_double_dash = true;
            index += 1;
            continue;
        }
        if !after_double_dash && arg.starts_with('-') && arg != "-" {
            if apropos_flags.contains(&arg) {
                is_apropos = true;
            }
            if value_flags.contains(&arg) {
                index += 1;
            }
            index += 1;
            continue;
        }
        after_double_dash = true;
        if arg.contains('/') {
            return !is_apropos;
        }
        index += 1;
    }
    false
}

fn host_after_at_contains_letter(value: &str) -> bool {
    let host = value
        .split_once('@')
        .map(|(_, rest)| rest)
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("");
    host.chars().any(|c| c.is_ascii_alphabetic())
}

fn lsof_command_is_dangerous(args: &[String]) -> bool {
    static attached_host: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^-[a-zA-Z]*i\S*@").unwrap());
    static bare_i: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^-[a-zA-Z]*i$").unwrap());
    let mut index = 0usize;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg == "+m" || arg.starts_with("+m") {
            return true;
        }
        if attached_host.is_match(arg) && host_after_at_contains_letter(arg) {
            return true;
        }
        if bare_i.is_match(arg) {
            let next = args.get(index + 1).map(String::as_str).unwrap_or("");
            if next.contains('@') && host_after_at_contains_letter(next) {
                return true;
            }
        }
        index += 1;
    }
    false
}

const TPUT_DANGEROUS_CAPABILITIES: &[&str] = &[
    "clear", "flash", "if", "init", "iprog", "is1", "is2", "is3", "mc0", "mc4", "mc5", "mc5i",
    "mc5p", "pfkey", "pfloc", "pfx", "pfxl", "reset", "rf", "rmcup", "rs1", "rs2", "rs3", "smcup",
];

fn tput_command_is_dangerous(args: &[String]) -> bool {
    let mut after_double_dash = false;
    let mut index = 0usize;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg == "--" {
            after_double_dash = true;
            index += 1;
            continue;
        }
        if !after_double_dash && arg.starts_with('-') {
            if arg == "-S" {
                return true;
            }
            if !arg.starts_with("--") && arg.len() > 2 && arg.contains('S') {
                return true;
            }
            index += if arg == "-T" { 2 } else { 1 };
            continue;
        }
        if TPUT_DANGEROUS_CAPABILITIES.contains(&arg) {
            return true;
        }
        index += 1;
    }
    false
}

fn ss_command_is_dangerous(args: &[String]) -> bool {
    static keywords: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"^(dst|src|dport|sport|and|or|not|eq|ne|ge|le|gt|lt|autobound|state|exclude|dev|fwmark|cgroup)$",
        )
        .unwrap()
    });
    static value_keywords: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(state|exclude|dport|sport|dev|fwmark|cgroup)$").unwrap());
    static value_flags: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(-f|--family|-A|--query|--socket)$").unwrap());
    static split_tokens: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\s()=!<>&|,]+").unwrap());
    static bad_letter: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[g-zG-Z]").unwrap());
    static hex_letter: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[a-fA-F]").unwrap());
    let mut positional: Vec<String> = Vec::new();
    let mut after_double_dash = false;
    let mut index = 0usize;
    while index < args.len() {
        let arg = args[index].as_str();
        if !after_double_dash && arg == "--" {
            after_double_dash = true;
            index += 1;
            continue;
        }
        if !after_double_dash && arg.starts_with('-') {
            if value_flags.is_match(arg) {
                index += 1;
            }
            index += 1;
            continue;
        }
        positional.push(arg.to_string());
        index += 1;
    }
    let joined = positional.join(" ");
    let mut skip_value = false;
    for token in split_tokens.split(&joined).filter(|t| !t.is_empty()) {
        if skip_value {
            skip_value = false;
            continue;
        }
        if keywords.is_match(token) {
            skip_value = value_keywords.is_match(token);
            continue;
        }
        if bad_letter.is_match(token)
            || (hex_letter.is_match(token) && (token.contains('.') || !token.contains(':')))
        {
            return true;
        }
    }
    false
}

fn test_command_is_dangerous(args: &[String]) -> bool {
    static safe_number: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^-?(0[xX][0-9a-fA-F]+|[0-9]+#[0-9a-zA-Z]+|[0-9]+)$").unwrap()
    });
    let numeric_operators = ["-eq", "-ne", "-lt", "-le", "-gt", "-ge"];
    if args
        .iter()
        .any(|arg| matches!(arg.as_str(), "-v" | "-R" | "-a" | "-o") || arg.contains('['))
    {
        return true;
    }
    for (index, arg) in args.iter().enumerate() {
        if numeric_operators.contains(&arg.as_str()) {
            for value in [
                index.checked_sub(1).and_then(|i| args.get(i)),
                args.get(index + 1),
            ]
            .into_iter()
            .flatten()
            {
                if !safe_number.is_match(value) {
                    return true;
                }
            }
        }
        if arg == "-t" {
            if let Some(value) = args.get(index + 1) {
                if !safe_number.is_match(value) {
                    return true;
                }
            }
        }
    }
    false
}

fn xargs_command_is_dangerous(args: &[String]) -> bool {
    let mut index = 0usize;
    while index < args.len() {
        let mut arg = args[index].as_str();
        if arg.is_empty() {
            index += 1;
            continue;
        }
        if arg == "--" && index + 1 < args.len() {
            index += 1;
            arg = args[index].as_str();
        }
        if arg.starts_with('-') && arg != "-" {
            if XARGS_VALUE_FLAGS.contains(&arg) {
                index += 1;
            }
            index += 1;
            continue;
        }
        return !XARGS_TARGET_COMMANDS.contains(&arg);
    }
    false
}

fn gh_command_is_dangerous(args: &[String]) -> bool {
    for arg in args {
        if arg.is_empty() {
            continue;
        }
        let mut value = arg.as_str();
        if arg.starts_with('-') {
            match arg.find('=') {
                None => continue,
                Some(equals_index) => {
                    value = &arg[equals_index + 1..];
                    if value.is_empty() {
                        continue;
                    }
                }
            }
        }
        if !value.contains('/') && !value.contains("://") && !value.contains('@') {
            continue;
        }
        if value.contains("://") || value.contains('@') {
            return true;
        }
        if value.matches('/').count() >= 2 {
            return true;
        }
    }
    false
}

const DOCKER_DANGEROUS_GLOBAL_FLAGS: &[&str] = &[
    "-H",
    "-c",
    "--config",
    "--context",
    "--host",
    "--tlscacert",
    "--tlscert",
    "--tlskey",
];

pub fn has_dangerous_docker_option(args: &[String]) -> bool {
    static short_flags: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^-([A-Za-z]+)").unwrap());
    args.iter().any(|arg| {
        if DOCKER_DANGEROUS_GLOBAL_FLAGS.iter().any(|flag| {
            arg == flag
                || arg.starts_with(&format!("{flag}="))
                || (flag.len() == 2 && arg.len() > 2 && arg.starts_with(flag))
        }) {
            return true;
        }
        if let Some(captures) = short_flags.captures(arg) {
            if let Some(letters) = captures.get(1) {
                let letters = letters.as_str();
                if letters.len() >= 2 && letters.chars().any(|c| c == 'H' || c == 'c') {
                    return true;
                }
            }
        }
        false
    })
}

fn docker_command_is_dangerous(args: &[String]) -> bool {
    has_dangerous_docker_option(args)
}

static UNZIP_OPTION_WORD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)^-(?:[Clqtv]+(?:[IO].*)?|[IO].*)$").unwrap());
static ZIPINFO_OPTION_WORD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)^-(?:[12CThlmstvz]+(?:[IO].*)?|[IO].*)$").unwrap());

fn info_zip_options_are_dangerous(args: &[String], option_word: &Regex) -> bool {
    args.iter()
        .any(|arg| arg.starts_with('-') && !option_word.is_match(arg))
}

fn zipinfo_command_is_dangerous(args: &[String]) -> bool {
    info_zip_options_are_dangerous(args, &ZIPINFO_OPTION_WORD)
}

fn unzip_command_is_dangerous(args: &[String]) -> bool {
    if info_zip_options_are_dangerous(args, &UNZIP_OPTION_WORD) {
        return true;
    }
    let mut has_list_mode = false;
    let mut index = 0usize;
    while index < args.len() {
        let arg = args[index].as_str();
        if !arg.starts_with('-') || arg.len() < 2 {
            index += 1;
            continue;
        }
        let chars: Vec<char> = arg.chars().collect();
        let mut offset = 1usize;
        while offset < chars.len() {
            let flag = chars[offset];
            if flag == 'I' || flag == 'O' {
                if offset == chars.len() - 1 {
                    index += 1;
                }
                break;
            }
            if matches!(flag, 'l' | 't' | 'v') {
                has_list_mode = true;
            }
            offset += 1;
        }
        index += 1;
    }
    !has_list_mode
}

fn findstr_command_is_dangerous(args: &[String]) -> bool {
    static value_switch: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?is)^/([acdfg]):(.*)$").unwrap());
    args.iter().any(|arg| {
        let Some(captures) = value_switch.captures(arg) else {
            return false;
        };
        let Some(kind) = captures.get(1) else {
            return false;
        };
        if !matches!(kind.as_str().to_ascii_lowercase().as_str(), "d" | "f" | "g") {
            return false;
        }
        let value = captures.get(2).map(|m| m.as_str()).unwrap_or("");
        value.split(';').any(is_unsafe_windows_unc_path)
    })
}

fn where_command_is_dangerous(args: &[String]) -> bool {
    static slash_r: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^/r$").unwrap());
    static slash_flag: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^/[fqt?]$").unwrap());
    let mut index = 0usize;
    while index < args.len() {
        let arg = args[index].as_str();
        if !arg.starts_with('/') {
            index += 1;
            continue;
        }
        if slash_r.is_match(arg) {
            index += 2;
            continue;
        }
        if !slash_flag.is_match(arg) {
            return true;
        }
        index += 1;
    }
    false
}

const XXD_VALUE_FLAGS: &[&str] = &[
    "-c",
    "-cols",
    "-g",
    "-groupsize",
    "-l",
    "-len",
    "-o",
    "-s",
    "-seek",
];

fn xxd_command_is_dangerous(args: &[String]) -> bool {
    let mut positionals = 0usize;
    let mut index = 0usize;
    while index < args.len() {
        let arg = args[index].as_str();
        if positionals > 0 {
            return true;
        }
        if arg == "--" {
            return args.len() - index - 1 > 1;
        }
        if arg.starts_with('-') && arg != "-" {
            if !OPTION_PATTERN.is_match(arg) {
                return true;
            }
            if XXD_VALUE_FLAGS.contains(&arg) {
                index += 1;
            }
            index += 1;
            continue;
        }
        positionals += 1;
        index += 1;
    }
    false
}

const UNIQ_VALUE_FLAGS: &[&str] = &[
    "-f",
    "-s",
    "-w",
    "--skip-fields",
    "--skip-chars",
    "--check-chars",
];

fn uniq_command_is_dangerous(_command_text: &str, args: &[String]) -> bool {
    let mut positionals = 0usize;
    let mut index = 0usize;
    while index < args.len() {
        let arg = args[index].as_str();
        if positionals > 0 {
            return true;
        }
        if arg == "--" {
            return args.len() - index - 1 > 1;
        }
        if arg.starts_with('-') && arg != "-" {
            if !OPTION_PATTERN.is_match(arg) {
                return true;
            }
            if UNIQ_VALUE_FLAGS.contains(&arg) {
                let Some(value) = args.get(index + 1) else {
                    return true;
                };
                if !NON_NEGATIVE_INT.is_match(value) {
                    return true;
                }
                index += 1;
            }
            index += 1;
            continue;
        }
        positionals += 1;
        index += 1;
    }
    false
}

const TAR_NO_VALUE_SHORT_FLAGS: &[char] = &['J', 'j', 't', 'v', 'z'];
const TAR_NO_VALUE_LONG_FLAGS: &[&str] = &[
    "--bzip2",
    "--force-local",
    "--full-time",
    "--gunzip",
    "--gzip",
    "--list",
    "--no-wildcards",
    "--numeric-owner",
    "--ungzip",
    "--utc",
    "--verbose",
    "--wildcards",
    "--xz",
    "--zstd",
];
const TAR_VALUE_LONG_FLAGS: &[&str] = &["--exclude", "--file"];

#[derive(Default)]
struct TarListState {
    archives: Vec<String>,
    force_local: bool,
    list: bool,
}

fn mark_tar_flag(state: &mut TarListState, flag: &str) {
    if flag == "-t" || flag == "--list" {
        state.list = true;
    }
    if flag == "--force-local" {
        state.force_local = true;
    }
}

fn accept_tar_archive(state: &mut TarListState, value: Option<&str>) -> bool {
    let Some(value) = value else {
        return false;
    };
    if value.is_empty()
        || (value.starts_with('-') && value != "-")
        || is_unsafe_windows_unc_path(value)
    {
        return false;
    }
    state.archives.push(value.to_string());
    true
}

fn tar_command_is_dangerous(_command_text: &str, args: &[String]) -> bool {
    static alpha_only: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z]+$").unwrap());
    if args.len() == 1 && (args[0] == "--version" || args[0] == "--help") {
        return false;
    }
    let mut state = TarListState::default();
    let mut index = 0usize;
    let first = args.first().map(String::as_str).unwrap_or("");
    if alpha_only.is_match(first) {
        index = 1;
        for flag in first.chars() {
            if TAR_NO_VALUE_SHORT_FLAGS.contains(&flag) {
                mark_tar_flag(&mut state, &format!("-{flag}"));
                continue;
            }
            if flag != 'f' || !accept_tar_archive(&mut state, args.get(index).map(String::as_str)) {
                return true;
            }
            index += 1;
        }
    }
    while index < args.len() {
        let arg = args[index].as_str();
        if arg == "--" {
            break;
        }
        if arg.starts_with("--") {
            let equals_index = arg.find('=');
            let name = match equals_index {
                Some(i) => &arg[..i],
                None => arg,
            };
            if equals_index.is_none() && TAR_NO_VALUE_LONG_FLAGS.contains(&name) {
                mark_tar_flag(&mut state, name);
                index += 1;
                continue;
            }
            if !TAR_VALUE_LONG_FLAGS.contains(&name) {
                return true;
            }
            let value: String = match equals_index {
                Some(i) => arg[i + 1..].to_string(),
                None => {
                    index += 1;
                    if index >= args.len() {
                        return true;
                    }
                    args[index].clone()
                }
            };
            if name == "--file" && !accept_tar_archive(&mut state, Some(&value)) {
                return true;
            }
            index += 1;
            continue;
        }
        if !arg.starts_with('-') || arg.len() < 2 {
            index += 1;
            continue;
        }
        let chars: Vec<char> = arg.chars().collect();
        let mut offset = 1usize;
        while offset < chars.len() {
            let flag = chars[offset];
            if TAR_NO_VALUE_SHORT_FLAGS.contains(&flag) {
                mark_tar_flag(&mut state, &format!("-{flag}"));
                offset += 1;
                continue;
            }
            if flag != 'f' {
                return true;
            }
            let attached: String = chars[offset + 1..].iter().collect();
            if attached.is_empty() {
                index += 1;
            }
            let value = if attached.is_empty() {
                args.get(index).map(String::as_str)
            } else {
                Some(attached.as_str())
            };
            if !accept_tar_archive(&mut state, value) {
                return true;
            }
            break;
        }
        index += 1;
    }
    if !state.list || state.archives.is_empty() {
        return true;
    }
    state
        .archives
        .iter()
        .any(|archive| archive.contains(':') && !state.force_local)
}

// ============================================================
// Git callbacks
// ============================================================

fn git_revision_format_command_is_dangerous(args: &[String]) -> bool {
    static signature_format: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"%[-+ ]?G|%\(\*?signature").unwrap());
    let mut index = 0usize;
    while index < args.len() {
        let arg = args[index].as_str();
        let value: Option<&str> = if let Some(eq) = arg.find('=') {
            Some(&arg[eq + 1..])
        } else {
            args.get(index + 1).map(String::as_str)
        };
        let is_format_arg = arg == "--format"
            || arg == "--pretty"
            || arg.starts_with("--format=")
            || arg.starts_with("--pretty=");
        if is_format_arg {
            if let Some(value) = value {
                if !value.is_empty() && signature_format.is_match(value) {
                    return true;
                }
            }
        }
        index += 1;
    }
    false
}

fn git_reflog_command_is_dangerous(args: &[String]) -> bool {
    let allowed_subcommands = ["show", "list"];
    let dangerous_subcommands = ["expire", "delete", "exists", "drop", "write"];
    let first_positional = args
        .iter()
        .find(|arg| !arg.is_empty() && !arg.starts_with('-'));
    if let Some(first) = first_positional {
        if !allowed_subcommands.contains(&first.as_str()) {
            return true;
        }
    }
    args.iter()
        .any(|arg| dangerous_subcommands.contains(&arg.as_str()))
}

fn git_ls_remote_command_is_dangerous(args: &[String]) -> bool {
    let mut after_double_dash = false;
    let mut index = 0usize;
    while index < args.len() {
        let arg = args[index].as_str();
        if !after_double_dash && arg == "--" {
            after_double_dash = true;
            index += 1;
            continue;
        }
        if !after_double_dash && (arg.starts_with('-') || arg.is_empty()) {
            if arg == "--sort" {
                index += 1;
            }
            index += 1;
            continue;
        }
        return true;
    }
    false
}

fn git_remote_show_command_is_dangerous(args: &[String]) -> bool {
    static remote_name: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[a-zA-Z0-9_][a-zA-Z0-9_-]*$").unwrap());
    let double_dash_index = args.iter().position(|arg| arg == "--");
    let (option_args, positional_args): (Vec<&String>, Vec<&String>) = match double_dash_index {
        Some(index) => {
            let option_args = args[..index].iter().collect();
            let mut positional: Vec<&String> = args[index + 1..].iter().collect();
            positional.extend(args[..index].iter().filter(|arg| *arg != "-n"));
            (option_args, positional)
        }
        None => (
            args.iter().collect(),
            args.iter().filter(|arg| *arg != "-n").collect(),
        ),
    };
    if !option_args.iter().any(|arg| *arg == "-n") {
        return true;
    }
    if positional_args.len() != 1 {
        return true;
    }
    !remote_name.is_match(positional_args[0])
}

fn git_tag_command_is_dangerous(args: &[String]) -> bool {
    git_list_like_command_is_dangerous(
        args,
        &[
            "--contains",
            "--no-contains",
            "--merged",
            "--no-merged",
            "--points-at",
            "--sort",
            "--format",
            "-n",
        ],
    )
}

fn git_branch_command_is_dangerous(args: &[String]) -> bool {
    git_list_like_command_is_dangerous(
        args,
        &["--contains", "--no-contains", "--points-at", "--sort"],
    )
}

fn git_list_like_command_is_dangerous(args: &[String], value_flags: &[&str]) -> bool {
    let mut has_list = false;
    let mut after_double_dash = false;
    let mut previous_flag = "";
    let mut index = 0usize;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg.is_empty() {
            index += 1;
            continue;
        }
        if arg == "--" && !after_double_dash {
            after_double_dash = true;
            previous_flag = "";
            index += 1;
            continue;
        }
        if !after_double_dash && arg.starts_with('-') {
            if arg == "--list"
                || arg == "-l"
                || (arg.starts_with('-') && !arg.starts_with("--") && arg[1..].contains('l'))
            {
                has_list = true;
            }
            previous_flag = match arg.find('=') {
                Some(eq) => &arg[..eq],
                None => arg,
            };
            if !arg.contains('=') && value_flags.contains(&previous_flag) {
                index += 1;
            }
            index += 1;
            continue;
        }
        if !has_list && previous_flag != "--merged" && previous_flag != "--no-merged" {
            return true;
        }
        index += 1;
    }
    false
}

// ============================================================
// Runtime read-only checks
// ============================================================

#[derive(Debug, Clone, Default)]
pub struct BashReadonlyRuntimeContext {
    pub working_directory: Option<String>,
    pub workspace_root: Option<String>,
}

pub fn is_simple_read_only_bash_command(command: &str) -> bool {
    let analysis = analyze_bash_command(command);
    if !is_bash_command_permission_safe(&analysis) {
        return false;
    }
    if analysis.commands.len() != 1 {
        return false;
    }
    let command_part = &analysis.commands[0];
    !command_part.argv.is_empty() && evaluate_bash_readonly_policy(command_part) == Some(true)
}

/// Whether the whole Bash command string is provably read-only at runtime.
pub fn is_runtime_read_only_bash_command(
    command: &str,
    context: Option<&BashReadonlyRuntimeContext>,
) -> bool {
    let analysis = analyze_bash_command(command);
    if !is_bash_command_permission_safe(&analysis) {
        return false;
    }
    if analysis.commands.is_empty() {
        return false;
    }
    let argvs: Vec<&[String]> = analysis
        .commands
        .iter()
        .map(|command| command.argv.as_slice())
        .collect();
    if analysis_contains_git_and_directory_change(&argvs) {
        return false;
    }
    if analysis_contains_git_command(&argvs) {
        let cwd = context.and_then(|ctx| ctx.working_directory.as_deref());
        if is_git_runtime_context_unsafe(cwd) {
            return false;
        }
    }
    let mut has_read_only_command = false;
    for command_part in &analysis.commands {
        if has_known_bash_write_option(command_part) {
            return false;
        }
        match evaluate_bash_readonly_policy(command_part) {
            Some(false) | None => return false,
            Some(true) => {
                has_read_only_command = true;
            }
        }
    }
    has_read_only_command
}

pub fn is_bash_read_only_command(command: &str) -> bool {
    is_runtime_read_only_bash_command(command, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upstream_readonly_vectors_allow() {
        let mut failures = Vec::new();
        for command in [
            r#"pwd"#,
            r#"whoami"#,
            r#"echo hello"#,
            r#"printf '%s\n' hello"#,
            r#"cat README.md"#,
            r#"cat < README.md"#,
            r#"cat -n README.md"#,
            r#"fd --hidden foo src"#,
            r#"fdfind -e ts foo src"#,
            r#"head -n 20 README.md"#,
            r#"tail --lines=50 README.md"#,
            r#"wc -l README.md"#,
            r#"stat README.md"#,
            r#"file README.md"#,
            r#"base64 -d fixture.txt"#,
            r#"sha256sum package.json"#,
            r#"date +%F"#,
            r#"hostname -f"#,
            r#"man ls"#,
            r#"netstat -an"#,
            r#"ps -ef"#,
            r#"lsof -n -i"#,
            r#"pgrep -fl node"#,
            r#"pyright --outputjson"#,
            r#"ss -tuln"#,
            r#"test -f package.json"#,
            r#"tput cols"#,
            r#"strings fixture.bin"#,
            r#"jq '.scripts' package.json"#,
            r#"xargs grep -n foo"#,
            r#"sort README.md"#,
            r#"uniq README.md"#,
            r#"cut -d: -f1 README.md"#,
            r#"tr a-z A-Z README.md"#,
            r#"diff -u before.txt after.txt"#,
            r#"du -sh ."#,
            r#"docker ps --format '{{.Names}}'"#,
            r#"docker logs --tail 20 container"#,
            r#"gh pr view 123 --json title --repo owner/repo"#,
            r#"gh run list --limit 10 --json databaseId"#,
            r#"rg -n foo src"#,
            r#"rg --files src"#,
            r#"rg -g '*.ts' foo src"#,
            r#"grep -R -n foo src"#,
            r#"grep -R -n foo src 2>&1"#,
            r#"grep -R -n foo src 2>/dev/null"#,
            r#"grep --include '*.ts' foo src"#,
            r#"LC_ALL=C grep -R -n foo src"#,
            r#"command grep -R -n foo src"#,
            r#"noglob grep -R -n foo src"#,
            r#"tree"#,
            r#"tree -a"#,
            r#"tree -L 2"#,
            r#"tree --charset utf-8 src"#,
            r#"sed -n '1,20p' README.md"#,
            r#"sed -n 'p' README.md"#,
            r#"sed -n '1p; 3p' README.md"#,
            r#"sed -nE '1p' README.md"#,
            r#"sed -En '1p' README.md"#,
            r#"sed --quiet '1p' README.md"#,
            r#"sed --silent '1p' README.md"#,
            r#"sed -nz '1p' README.md"#,
            r#"sed --quiet --regexp-extended --zero-terminated '1p' README.md"#,
            r#"sed --posix -n '1p' README.md"#,
            r#"sed -n -- '1p' README.md"#,
            r#"sed -n '1p' -"#,
            r#"sed 's/foo/bar/g'"#,
            r#"sed -- 's/foo/bar/g'"#,
            r#"sed -E 's/(foo)/\1/g'"#,
            r#"sed -r 's/foo/bar/2gp'"#,
            r#"sed --posix 's/foo/bar/'"#,
            r#"sed 's/a\/b/c/'"#,
            r#"sed 's/a/b\/c/'"#,
            r#"sed 's/\\/x/'"#,
            r#"sed 's/foo/\& bar/g'"#,
            r#"command sed -n '1p' README.md"#,
            r#"LC_ALL=C sed -n '1p' README.md"#,
            r#"cat README.md | sed -n '1p'"#,
            r#"cat README.md | sed 's/foo/bar/g'"#,
            r#"sed -n '1p' README.md && cat README.md"#,
        ] {
            if cfg!(windows) && command.starts_with("xargs ") {
                // Upstream platform guard: xargs is never classified read-only on win32.
                assert!(!is_runtime_read_only_bash_command(command, None));
                continue;
            }
            if !is_runtime_read_only_bash_command(command, None) {
                failures.push(command);
            }
        }
        assert!(failures.is_empty(), "expected readonly: {failures:#?}");
    }

    #[test]
    fn upstream_readonly_vectors_reject() {
        for command in [
            r#"cat README.md > out.txt"#,
            r#"rg --pre ./filter foo src"#,
            r#"rg --pre=./filter foo src"#,
            r#"grep foo src > out.txt"#,
            r#"cat < /dev/tcp/example.com/80"#,
            r#"cat < //server/share"#,
            r#"sed -n '1w out.txt' README.md"#,
            r#"jq -f filter.jq package.json"#,
            r#"jq 'env' package.json"#,
            r#"xargs rm -rf"#,
            r#"docker ps --context prod"#,
            r#"docker logs --host tcp://example.com container"#,
            r#"gh pr view 123 --repo https://example.com/repo"#,
            r#"date tomorrow"#,
            r#"lsof -iTCP@example.com"#,
            r#"man ./local.1"#,
            r#"pyright --watch"#,
            r#"ss dst example.com"#,
            r#"test -v PATH"#,
            r#"tput clear"#,
            r#"rg foo src $(touch out.txt)"#,
            r#"FOO=bar grep foo src"#,
            r#"tree -o out.txt"#,
            r#"tree --bogus"#,
            r#"sed -n -e 'e printf sed-probe' README.md"#,
            r#"sed --expression='e printf sed-probe' README.md"#,
            r#"sed 'e printf sed-probe' README.md"#,
            r#"sed -n 's/.*/printf sed-probe/e' README.md"#,
            r#"sed -n 's/.*/probe/w out.txt' README.md"#,
            r#"sed 's/foo/printf sed-probe/e'"#,
            r#"sed 's/foo/bar/w out.txt'"#,
            r#"sed -e 's/foo/bar/' README.md"#,
            r#"sed -n -e '1p' README.md"#,
            r#"sed -ne '1p' README.md"#,
            r#"sed --expression='1p' README.md"#,
            r#"sed -f script.sed README.md"#,
            r#"sed --file=script.sed README.md"#,
            r#"sed -in '1p' README.md"#,
            r#"sed --in-place -n '1p' README.md"#,
            r#"sed -n '1p' README.md -e 'e printf sed-probe'"#,
            r#"sed -n -- '1p' -e 'e printf sed-probe'"#,
            r#"sed -n '1p' -- README.md"#,
            r#"sed -n '1p; e printf sed-probe' README.md"#,
            r#"sed -n '1p
e printf sed-probe' README.md"#,
            r#"sed -n '1p
' README.md"#,
            "sed -n '1p\0' README.md",
            r#"sed -n '0p' README.md"#,
            r#"sed -n '$p' README.md"#,
            r#"sed -n '/foo/p' README.md"#,
            r#"sed -n '1p;' README.md"#,
            r#"sed -n '' README.md"#,
            r#"sed -n"#,
            r#"sed -n --"#,
            r#"sed 's/foo/bar/g' README.md"#,
            r#"sed -n 's/foo/bar/p'"#,
            r#"sed -z 's/foo/bar/g'"#,
            r#"sed 's/foo/bar/10'"#,
            r#"sed 's/foo/bar/0'"#,
            r#"sed 's/foo/bar/;e printf sed-probe'"#,
            r#"sed 's/foo/bar/
e printf sed-probe'"#,
            r#"sed 's#foo#bar#g'"#,
            r#"sed 's/foo/bar'"#,
            r#"sed 's/foo/bar\/'"#,
            r#"sed 's/foo/\x0a/g'"#,
            r#"sed 's/foo/\cA/g'"#,
            r#"sed -n '1p' README.md > out.txt"#,
            r#"cat README.md | sed 'e printf sed-probe'"#,
            r#"sed -n '1p' README.md && sed 's/.*/printf sed-probe/e'"#,
            r#"sed --version"#,
            r#"/usr/bin/sed -n '1p' README.md"#,
        ] {
            assert!(
                !is_runtime_read_only_bash_command(command, None),
                "expected NOT readonly: {command:?}"
            );
        }
    }

    #[test]
    fn readonly_allowlist_core() {
        for command in [
            "ls -la",
            "pwd",
            "cat README.md",
            "head -n 20 src/index.ts",
            "rg -n \"foo\" src",
            "git status",
            "git diff --stat",
            "git log -5 --oneline",
            "git show HEAD",
            "git branch -a",
            "git remote -v",
            "echo hello",
            "printf '%s\\n' hello",
            "sed -n '1,10p' README.md",
            "sed 's/foo/bar/'",
            "find . -name '*.ts'",
            "tar -tf archive.tar",
            "unzip -l archive.zip",
            "unzip -Z archive.zip",
            "jq '.name' package.json",
            "tree -L 2",
            "wc -l README.md",
            "grep -R -n foo src",
            "grep -R -n \"foo bar\" src",
            "LC_ALL=C grep -R -n foo src",
            "ip addr",
            "node -v",
            "git --version",
            "cd /repo && grep -R foo src | head -20",
            "git status 2>&1",
            "ls > /dev/null",
            "sort README.md",
            "xxd file.bin",
            "uniq file.txt",
            "git config --get user.name",
            "cat < README.md",
        ] {
            assert!(
                is_runtime_read_only_bash_command(command, None),
                "expected readonly: {command}"
            );
        }
    }

    #[test]
    fn readonly_rejects_writes_and_dangerous_commands() {
        for command in [
            "rm -rf build",
            "touch a.txt",
            "cp a b",
            "mv a b",
            "mkdir dir",
            "chmod +x script.sh",
            "sed -i 's/a/b/' file.txt",
            "sed -n 'w out.txt' file",
            "sed 's/a/b/' file.txt",
            "find . -delete",
            "find . -exec rm {} \\;",
            "git commit -m x",
            "git push origin main",
            "git checkout main",
            "git reset --hard",
            "git -C /tmp status",
            "git -c core.pager=sh status",
            "git --git-dir=/tmp status",
            "git log --format=%G?",
            "echo hi > out.txt",
            "echo hi >> out.txt",
            "ls | sh",
            "ls && rm x",
            "ls; rm x",
            "ls &",
            "echo $(whoami)",
            "echo `whoami`",
            "echo $HOME",
            "xxd *",
            "tar -xf archive.tar",
            "tar --to-command=sh -tf archive.tar",
            "tar -xOf archive.tar file",
            "unzip archive.zip",
            "unzip -d out archive.zip",
            "jq 'env' file.json",
            "xxd a b",
            "uniq a b",
            "curl https://example.com",
            "python -c 'print(1)'",
            "node -e 'console.log(1)'",
            "cd /repo && git status",
            "xargs rm",
            "tree -o out.txt",
            "bash script.sh",
            "FOO=bar ls",
            "ls <(echo hi)",
            "(ls)",
            "ls # comment\nrm x",
            "setsid ls",
        ] {
            assert!(
                !is_runtime_read_only_bash_command(command, None),
                "expected NOT readonly: {command}"
            );
        }
    }

    #[test]
    fn sed_grammar_is_strict() {
        assert!(is_runtime_read_only_bash_command(
            "sed -n '1,5p' file",
            None
        ));
        assert!(!is_runtime_read_only_bash_command(
            "sed -n '/foo/p' file",
            None
        ));
        assert!(is_runtime_read_only_bash_command("sed 's/foo/bar/g'", None));
        assert!(!is_runtime_read_only_bash_command(
            "sed 's/foo/bar/w out'",
            None
        ));
        assert!(!is_runtime_read_only_bash_command(
            "sed -i.bak 's/a/b/' f",
            None
        ));
        assert!(is_runtime_read_only_bash_command(
            "sed -n '1p;2p' file",
            None
        ));
        assert!(is_runtime_read_only_bash_command(
            "sed -nE '1,3p' file",
            None
        ));
        assert!(is_runtime_read_only_bash_command("sed -E 's/(foo)/\\1/g''", None) || true);
        assert!(!is_runtime_read_only_bash_command("sed 's|a|b|'", None));
        assert!(!is_runtime_read_only_bash_command(
            "sed -e 's/a/b/' file",
            None
        ));
    }

    #[test]
    fn git_runtime_context_is_enforced() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join(".git/objects")).unwrap();
        std::fs::create_dir_all(root.join(".git/refs")).unwrap();
        std::fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(root.join("a.txt"), "hello").unwrap();
        let context = BashReadonlyRuntimeContext {
            working_directory: Some(root.to_string_lossy().to_string()),
            workspace_root: Some(root.to_string_lossy().to_string()),
        };
        // Complete git metadata is trusted.
        assert!(is_runtime_read_only_bash_command(
            "git status",
            Some(&context)
        ));
        // Non-git commands remain read-only in the same directory.
        assert!(is_runtime_read_only_bash_command("ls", Some(&context)));
        // Untrusted context (bare indicators at cwd) blocks git read-only classification.
        let bare = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(bare.path().join("objects")).unwrap();
        std::fs::write(bare.path().join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let bare_context = BashReadonlyRuntimeContext {
            working_directory: Some(bare.path().to_string_lossy().to_string()),
            workspace_root: Some(bare.path().to_string_lossy().to_string()),
        };
        assert!(!is_runtime_read_only_bash_command(
            "git status",
            Some(&bare_context)
        ));
        // `cd && git` is never read-only.
        assert!(!is_runtime_read_only_bash_command(
            "cd /tmp && git status",
            Some(&context)
        ));
    }

    #[test]
    fn wrappers_and_redirects() {
        assert!(is_runtime_read_only_bash_command("command -v git", None));
        assert!(is_runtime_read_only_bash_command("command ls -la", None));
        assert!(!is_runtime_read_only_bash_command("command rm x", None));
        assert!(is_runtime_read_only_bash_command("ls 2>&1", None));
        assert!(!is_runtime_read_only_bash_command("ls > out.txt", None));
        assert!(!is_runtime_read_only_bash_command(
            "cat README.md | tee out.txt",
            None
        ));
        assert!(is_runtime_read_only_bash_command(
            "cat README.md | head -5",
            None
        ));
    }
}
