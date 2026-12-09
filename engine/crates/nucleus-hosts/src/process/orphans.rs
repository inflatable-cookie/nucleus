//! Terminal cleanup only. Candidates come from the shared cwd census.
//! An orphan tree is stopped only when one of its processes runs the checkout's own code.
//! Provider helpers have their own evidence in `helpers`.
//! Immediately before signalling, check cwd, parentage and process identity.
mod helpers;

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use rustix::process::{Pid, Signal, kill_process};
use serde::Serialize;
use std::io;

use super::{HostError, Inventory, MAX_PROBE_OUTPUT, parse_uid, read_listing, verify_roots};

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct OrphanProcess {
    pid: u32,
    root: u32,
    parent: u32,
    started: String,
    command: String,
    /// The provider app-server that started this helper's tree. Absent for orphans.
    #[serde(skip_serializing_if = "Option::is_none")]
    provider: Option<u32>,
}

/// One scan of the orphan trees under a checkout or run scratch.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct OrphanScan {
    /// Trees that run the task's own code, children before parents.
    pub targets: Vec<OrphanProcess>,
    /// Shared services that only inherited the cwd. They are never signalled.
    pub retained: Vec<OrphanProcess>,
}

impl Inventory {
    /// Walk `root` and its descendants in breadth-first order, returning `None`
    /// if the tree contains the host runtime or this process.
    fn descendant_tree(&self, root: u32, host: u32) -> Option<Vec<u32>> {
        let mut tree = vec![root];
        let mut index = 0;
        while let Some(&parent) = tree.get(index) {
            let start = tree.len();
            tree.extend(
                self.processes
                    .iter()
                    .filter_map(|(&pid, process)| (process.parent == parent).then_some(pid)),
            );
            tree[start..].sort_unstable();
            index += 1;
        }
        (!tree.contains(&host) && !tree.contains(&std::process::id())).then_some(tree)
    }

    pub(crate) async fn terminal_orphans(
        &self,
        checkout: &Path,
        scratch: &Path,
    ) -> Result<OrphanScan, HostError> {
        verify_roots(&[Some(checkout)]).await?;
        let mut trees = Vec::new();
        for (&root, paths) in &self.processes {
            if root <= 1 || paths.parent != 1 || paths.ambiguous_path || !paths.under(checkout) {
                continue;
            }
            let (host, _) = self.runtime.as_ref().ok_or(HostError::Uncertain)?;
            if let Some(tree) = self.descendant_tree(root, *host) {
                trees.push(tree);
            }
        }
        // Sorting by root keeps the recorded evidence identical across passes.
        trees.sort_by_key(|tree| tree[0]);
        let members: BTreeSet<u32> = trees.iter().flatten().copied().collect();
        // Taken before any evidence read: a PID reused during this scan starts at or after it.
        let observed = observed_seconds()?;
        let lines = command_lines(&members, scratch).await?;
        let ids: BTreeMap<u32, u32> = trees
            .iter()
            .flat_map(|tree| tree.iter().map(|&pid| (pid, tree[0])))
            .collect();
        let mut current = process_identities(&ids, scratch).await?;
        // Skip processes that have not settled yet so one young process cannot
        // cancel the sweep of settled orphans. Remaining identities must still
        // match their own-code evidence from the same start time.
        current.retain(|_, identity| settled(&identity.started, observed));
        for (pid, identity) in &current {
            let same = lines
                .get(pid)
                .is_some_and(|line| line.started == identity.started);
            if !same {
                return Err(HostError::Uncertain);
            }
        }
        let mut scan = OrphanScan::default();
        for tree in &trees {
            let owned = tree.iter().any(|pid| {
                current.contains_key(pid)
                    && lines.get(pid).is_some_and(|line| {
                        runs_checkout_code(&line.executable, &line.arguments, checkout)
                    })
            });
            if owned {
                // Signal children before their parents. Recheck membership at signal time.
                scan.targets
                    .extend(tree.iter().rev().filter_map(|pid| current.remove(pid)));
            } else {
                scan.retained
                    .extend(tree.iter().filter_map(|pid| current.remove(pid)));
            }
        }
        scan.retained.sort_by_key(|process| process.pid);
        Ok(scan)
    }
}

/// A process counts as the same one across reads only if it started this many whole
/// seconds before the scan. `ps` reports start times to the second, so a newer process
/// could share an old one's start time; this margin rules that out.
const SETTLE_SECONDS: i64 = 2;

/// Month abbreviations as `ps` prints them in lstart.
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

fn settled(started: &str, observed: i64) -> bool {
    start_epoch(started).is_some_and(|start| start + SETTLE_SECONDS <= observed)
}

fn observed_seconds() -> Result<i64, HostError> {
    #[cfg(test)]
    if let Ok(observed) = SCAN_FIXTURE.try_with(|fixture| fixture.observed) {
        return Ok(observed);
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| HostError::Uncertain)?;
    i64::try_from(now.as_secs()).map_err(|_| HostError::Uncertain)
}

/// Seconds since the Unix epoch for a `ps` lstart value, which is UTC under TZ=UTC.
fn start_epoch(started: &str) -> Option<i64> {
    let words: Vec<&str> = started.split_ascii_whitespace().collect();
    let [_weekday, month, day, clock, year] = words.as_slice() else {
        return None;
    };
    let month = i64::try_from(MONTHS.iter().position(|name| name == month)?).ok()? + 1;
    let day: i64 = day.parse().ok()?;
    let year: i64 = year.parse().ok()?;
    let mut clock = clock.split(':').map(|part| part.parse::<i64>().ok());
    let (hour, minute, second) = (clock.next()??, clock.next()??, clock.next()??);
    if clock.next().is_some() {
        return None;
    }
    Some(days_from_civil(year, month, day) * 86_400 + hour * 3_600 + minute * 60 + second)
}

/// Days since 1970-01-01 in the proleptic Gregorian calendar.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_from_march = (month + 9) % 12;
    let day_of_year = (153 * month_from_march + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// Own-code evidence for one member of a candidate tree, bound to its start time.
#[cfg_attr(test, derive(Clone))]
struct Evidence {
    started: String,
    executable: String,
    arguments: String,
}

/// Executable path and argument string for each member of the candidate trees.
/// Both reads must name the same start time, or the PID changed hands between them.
async fn command_lines(
    pids: &BTreeSet<u32>,
    scratch: &Path,
) -> Result<BTreeMap<u32, Evidence>, HostError> {
    if pids.is_empty() {
        return Ok(BTreeMap::new());
    }
    #[cfg(test)]
    if let Ok(lines) = SCAN_FIXTURE.try_with(|fixture| {
        pids.iter()
            .filter_map(|pid| fixture.lines.get(pid).map(|line| (*pid, line.clone())))
            .collect()
    }) {
        return Ok(lines);
    }
    let selected = pids
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let executables = ps_rows(&selected, "pid=,lstart=,comm=", scratch).await?;
    let arguments = ps_rows(&selected, "pid=,lstart=,args=", scratch).await?;
    let mut evidence = BTreeMap::new();
    for (pid, executable) in executables {
        // Absent from the second read: the process exited, so it is not a target.
        let Some(arguments) = arguments.get(&pid) else {
            continue;
        };
        if arguments.started != executable.started {
            return Err(HostError::Uncertain);
        }
        evidence.insert(
            pid,
            Evidence {
                started: executable.started,
                executable: executable.text,
                arguments: arguments.text.clone(),
            },
        );
    }
    Ok(evidence)
}

struct PsRow {
    started: String,
    text: String,
}

async fn ps_rows(
    selected: &str,
    format: &str,
    scratch: &Path,
) -> Result<BTreeMap<u32, PsRow>, HostError> {
    let listing = read_listing(
        "/bin/ps",
        &["-p", selected, "-o", format],
        Some(scratch),
        MAX_PROBE_OUTPUT,
    )
    .await?;
    if listing.exit == Some(1) && listing.output.is_empty() {
        return Ok(BTreeMap::new());
    }
    let (output, _) = listing.successful()?;
    let mut rows = BTreeMap::new();
    for line in std::str::from_utf8(&output)
        .map_err(|_| HostError::Protocol)?
        .lines()
    {
        let (pid, mut rest) = split_word(line);
        let pid = pid.parse().map_err(|_| HostError::Protocol)?;
        // lstart is five words; the text after them is the command.
        let mut started = Vec::with_capacity(5);
        for _ in 0..5 {
            let (word, next) = split_word(rest);
            if word.is_empty() {
                return Err(HostError::Protocol);
            }
            started.push(word);
            rest = next;
        }
        rows.insert(
            pid,
            PsRow {
                started: started.join(" "),
                text: rest.trim_end().to_owned(),
            },
        );
    }
    Ok(rows)
}

/// The first whitespace-delimited word and the text after it, with leading space trimmed.
fn split_word(text: &str) -> (&str, &str) {
    let text = text.trim_start();
    match text.find(char::is_whitespace) {
        Some(end) => (&text[..end], text[end..].trim_start()),
        None => (text, ""),
    }
}

/// The task's own code runs when its executable or an absolute argument names
/// the checkout. A relative argument is not evidence: the inherited cwd would
/// place it inside the checkout, which is exactly what a shared service does.
fn runs_checkout_code(executable: &str, arguments: &str, checkout: &Path) -> bool {
    let checkout = checkout.to_string_lossy();
    names_path(executable, &checkout) || names_path(arguments, &checkout)
}

/// True when `text` contains `root` as a whole path, not as a prefix of a sibling.
fn names_path(text: &str, root: &str) -> bool {
    text.match_indices(root).any(|(at, _)| {
        let before = text[..at].chars().next_back();
        let after = text[at + root.len()..].chars().next();
        !before.is_some_and(|c| c.is_alphanumeric() || "-_./~".contains(c))
            && !after.is_some_and(|c| c.is_alphanumeric() || "-_.".contains(c))
    })
}

/// The selected PIDs whose working directory is still under one of the roots.
#[cfg(not(target_os = "linux"))]
async fn cwd_within(
    pids: &[u32],
    roots: &[PathBuf],
    scratch: &Path,
) -> Result<BTreeSet<u32>, HostError> {
    if pids.is_empty() {
        return Ok(BTreeSet::new());
    }
    let selected = pids
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let listing = read_listing(
        "/usr/sbin/lsof",
        &["-a", "-p", &selected, "-d", "cwd", "-n", "-P", "-F0pfn"],
        Some(scratch),
        MAX_PROBE_OUTPUT,
    )
    .await?;
    Ok(listing
        .cwd_followup()
        .into_iter()
        .flatten()
        .filter(|(_, p)| {
            !p.ambiguous_path
                && p.cwd
                    .as_deref()
                    .is_some_and(|cwd| roots.iter().any(|root| cwd.starts_with(root)))
        })
        .map(|(pid, _)| pid)
        .collect())
}

/// Confirm each PID immediately before signalling. After TERM, a surviving
/// child can belong to launchd because its original parent has exited.
/// An orphan tree proves its cwd at the root. Every provider helper member
/// proves its own, and its root must still belong to the same app-server.
/// # Errors
/// An unreadable identity cannot authorize a signal.
pub async fn verify_orphans(
    targets: &[OrphanProcess],
    roots: &[PathBuf],
    scratch: &Path,
    force: bool,
) -> Result<Vec<OrphanProcess>, HostError> {
    verify_roots(
        &roots
            .iter()
            .map(|root| Some(root.as_path()))
            .collect::<Vec<_>>(),
    )
    .await?;
    let now =
        process_identities(&targets.iter().map(|p| (p.pid, p.root)).collect(), scratch).await?;
    let placed: Vec<u32> = targets
        .iter()
        .filter(|p| p.provider.is_some() || p.pid == p.root)
        .map(|p| p.pid)
        .collect();
    #[cfg(target_os = "linux")]
    let placed = super::linux::cwd_within(&placed, roots).await?;
    #[cfg(not(target_os = "linux"))]
    let placed = cwd_within(&placed, roots, scratch).await?;
    let mut allowed = BTreeSet::new();
    let mut result = Vec::new();
    for member in targets.iter().rev() {
        let Some(current) = now.get(&member.pid) else {
            continue;
        };
        if member.started != current.started || member.command != current.command {
            continue;
        }
        let reparented = force && current.parent == 1 && !now.contains_key(&member.parent);
        let owned = if member.pid == member.root {
            // An orphan root belongs to PID 1, a helper root to its app-server.
            current.parent == member.provider.unwrap_or(1) && placed.contains(&member.pid)
        } else if member.provider.is_some() {
            (allowed.contains(&member.root) || !now.contains_key(&member.root))
                && placed.contains(&member.pid)
                && (current.parent == member.parent || reparented)
        } else {
            (current.parent == member.parent && allowed.contains(&current.parent)) || reparented
        };
        if owned {
            allowed.insert(member.pid);
            result.push(member.clone());
        }
    }
    result.reverse();
    Ok(result)
}

impl OrphanProcess {
    /// Signal a verified member. Returns false if it has already exited.
    /// # Errors
    /// Returns the operating system's refusal if the signal could not be sent.
    pub fn signal(&self, force: bool) -> io::Result<bool> {
        let pid = i32::try_from(self.pid)
            .ok()
            .and_then(Pid::from_raw)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid process ID"))?;
        match kill_process(pid, if force { Signal::KILL } else { Signal::TERM }) {
            Ok(()) => Ok(true),
            Err(rustix::io::Errno::SRCH) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }
}

async fn process_identities(
    ids: &BTreeMap<u32, u32>,
    scratch: &Path,
) -> Result<BTreeMap<u32, OrphanProcess>, HostError> {
    let mut result = BTreeMap::new();
    if ids.is_empty() {
        return Ok(result);
    }
    #[cfg(test)]
    if let Ok(identities) = SCAN_FIXTURE.try_with(|fixture| {
        ids.iter()
            .filter_map(|(pid, &root)| {
                let mut identity = fixture.identities.get(pid)?.clone();
                identity.root = root;
                Some((*pid, identity))
            })
            .collect()
    }) {
        return Ok(identities);
    }
    let selected = ids.keys().map(u32::to_string).collect::<Vec<_>>().join(",");
    let listing = read_listing(
        "/bin/ps",
        &[
            "-p",
            &selected,
            "-o",
            "pid=,ppid=,uid=,stat=,lstart=,ucomm=",
        ],
        Some(scratch),
        MAX_PROBE_OUTPUT,
    )
    .await?;
    if listing.exit == Some(1) && listing.output.is_empty() {
        return Ok(result);
    }
    let (output, _) = listing.successful()?;
    for line in std::str::from_utf8(&output)
        .map_err(|_| HostError::Protocol)?
        .lines()
    {
        let words: Vec<_> = line.split_ascii_whitespace().collect();
        let [
            pid,
            parent,
            uid,
            status,
            weekday,
            month,
            day,
            clock,
            year,
            command @ ..,
        ] = words.as_slice()
        else {
            return Err(HostError::Protocol);
        };
        let pid: u32 = pid.parse().map_err(|_| HostError::Protocol)?;
        let parent = parent.parse().map_err(|_| HostError::Protocol)?;
        let root = *ids.get(&pid).ok_or(HostError::Protocol)?;
        if command.is_empty() {
            return Err(HostError::Protocol);
        }
        if parse_uid(uid)? == rustix::process::geteuid().as_raw() && !status.starts_with('Z') {
            result.insert(
                pid,
                OrphanProcess {
                    pid,
                    root,
                    parent,
                    started: [*weekday, *month, *day, *clock, *year].join(" "),
                    command: command.join(" "),
                    provider: None,
                },
            );
        }
    }
    Ok(result)
}

#[cfg(test)]
struct ScanFixture {
    observed: i64,
    created: i64,
    lines: BTreeMap<u32, Evidence>,
    identities: BTreeMap<u32, OrphanProcess>,
}

#[cfg(test)]
tokio::task_local! {
    static SCAN_FIXTURE: ScanFixture;
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{BTreeMap, HashMap},
        fmt::Write as _,
        fs::Permissions,
        os::unix::fs::PermissionsExt,
        path::Path,
    };

    use super::{
        Evidence, HostError, Inventory, OrphanProcess, OrphanScan, SCAN_FIXTURE, ScanFixture,
        names_path, runs_checkout_code, start_epoch,
    };

    fn fixture_base_pid() -> u32 {
        if std::process::id() >= 200_000 {
            10_000
        } else {
            200_000
        }
    }

    fn synthetic_inventory(rows: &[(u32, u32, Option<&Path>)], host: Option<u32>) -> Inventory {
        let mut lsof = Vec::new();
        let mut ps = String::new();
        for &(pid, parent, cwd) in rows {
            writeln!(ps, "{pid} {parent} 501 S").expect("format ps row");
            if let Some(cwd) = cwd {
                lsof.extend(format!("p{pid}\0\nfcwd\0n{}\0\n", cwd.display()).bytes());
            }
        }
        let mut inventory =
            Inventory::from_listings(&lsof, ps.as_bytes(), 501, 0).expect("synthetic inventory");
        inventory.runtime = host.map(|pid| (pid, HashMap::new()));
        inventory
    }

    fn identity(pid: u32, parent: u32, started: &str, command: &str) -> OrphanProcess {
        OrphanProcess {
            pid,
            root: 0,
            parent,
            started: started.to_owned(),
            command: command.to_owned(),
            provider: None,
        }
    }

    fn evidence(started: &str, executable: &str, arguments: &str) -> Evidence {
        Evidence {
            started: started.to_owned(),
            executable: executable.to_owned(),
            arguments: arguments.to_owned(),
        }
    }

    #[test]
    fn a_checkout_name_must_be_a_whole_path() {
        let root = "/work/ns-t-abc";
        assert!(names_path("/work/ns-t-abc", root));
        assert!(names_path(
            "node /work/ns-t-abc/node_modules/.bin/vite",
            root
        ));
        assert!(names_path("sh -c 'cd /work/ns-t-abc && run'", root));
        assert!(names_path("--path=/work/ns-t-abc/x", root));
        assert!(!names_path("/work/ns-t-abcd/x", root));
        assert!(!names_path("/other/work/ns-t-abc/x", root));
        assert!(!names_path("/work/ns-t-abc.bak", root));
    }

    #[test]
    fn lstart_converts_to_utc_epoch_seconds() {
        assert_eq!(super::start_epoch("Thu Jan  1 00:00:00 1970"), Some(0));
        assert_eq!(
            super::start_epoch("Thu Nov 26 09:56:51 2026"),
            Some(1_795_687_011)
        );
        assert_eq!(super::start_epoch("Thu Nov 26 09:56 2026"), None);
    }

    #[test]
    fn a_start_must_predate_the_scan_by_whole_seconds() {
        let start = super::start_epoch("Thu Nov 26 09:56:51 2026").unwrap();
        assert!(!super::settled("Thu Nov 26 09:56:51 2026", start + 1));
        assert!(super::settled("Thu Nov 26 09:56:51 2026", start + 2));
        assert!(!super::settled("not a start", start + 60));
    }

    #[test]
    fn a_shared_service_with_only_relative_arguments_is_not_own_code() {
        let checkout = Path::new("/work/ns-t-abc");
        assert!(!runs_checkout_code(
            "/usr/bin/limactl",
            "limactl hostagent default/diffdisk",
            checkout
        ));
        assert!(runs_checkout_code(
            "/usr/local/bin/node",
            "node node_modules/.bin/vite /work/ns-t-abc/src",
            checkout
        ));
    }

    #[tokio::test]
    async fn terminal_orphans_separates_own_code_from_retained_and_excludes_host_and_self() {
        let directory = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir()
            .expect("checkout");
        let checkout = directory.path().canonicalize().expect("canonical checkout");
        let elsewhere = Path::new("/elsewhere");
        let base = fixture_base_pid();
        let host = base + 31;
        let self_pid = std::process::id();
        let (r1, c1) = (base + 10, base + 11);
        let (r2, c2a, c2b, gc2) = (base + 20, base + 21, base + 23, base + 22);
        let (ret_root, ret_child) = (base + 15, base + 16);
        let host_root = base + 30;
        let self_root = base + 40;
        let outside = base + 50;

        let inventory = synthetic_inventory(
            &[
                (1, 0, Some(elsewhere)),
                (r2, 1, Some(&checkout)),
                (c2b, r2, Some(&checkout)),
                (c2a, r2, Some(&checkout)),
                (gc2, c2a, Some(&checkout)),
                (r1, 1, Some(&checkout)),
                (c1, r1, Some(&checkout)),
                (ret_root, 1, Some(&checkout)),
                (ret_child, ret_root, Some(&checkout)),
                (host_root, 1, Some(&checkout)),
                (host, host_root, Some(&checkout)),
                (self_root, 1, Some(&checkout)),
                (self_pid, self_root, Some(&checkout)),
                (outside, 1, Some(elsewhere)),
            ],
            Some(host),
        );

        let started = "Thu Nov 26 09:56:51 2026";
        let observed = start_epoch(started).expect("epoch") + 10;
        let own_args = format!("node {}/node_modules/.bin/vite", checkout.display());
        let fixture = ScanFixture {
            observed,
            created: observed - 100,
            lines: BTreeMap::from([
                (r1, evidence(started, "/bin/sh", "sh -c dev")),
                (c1, evidence(started, "/usr/local/bin/node", &own_args)),
                (r2, evidence(started, "/usr/local/bin/node", &own_args)),
                (c2a, evidence(started, "/bin/sh", "sh worker")),
                (c2b, evidence(started, "/bin/sh", "sh sibling")),
                (gc2, evidence(started, "/bin/sh", "sh grandchild")),
                (
                    ret_root,
                    evidence(started, "/usr/bin/limactl", "limactl hostagent default"),
                ),
                (
                    ret_child,
                    evidence(started, "/usr/bin/qemu", "qemu-system default/diffdisk"),
                ),
                (
                    host_root,
                    evidence(started, "/usr/local/bin/node", &own_args),
                ),
                (host, evidence(started, "/usr/local/bin/node", &own_args)),
                (
                    self_root,
                    evidence(started, "/usr/local/bin/node", &own_args),
                ),
                (
                    self_pid,
                    evidence(started, "/usr/local/bin/node", &own_args),
                ),
            ]),
            identities: BTreeMap::from([
                (r1, identity(r1, 1, started, "sh")),
                (c1, identity(c1, r1, started, "node")),
                (r2, identity(r2, 1, started, "node")),
                (c2a, identity(c2a, r2, started, "sh")),
                (c2b, identity(c2b, r2, started, "sh")),
                (gc2, identity(gc2, c2a, started, "sh")),
                (ret_root, identity(ret_root, 1, started, "limactl")),
                (ret_child, identity(ret_child, ret_root, started, "qemu")),
                (host_root, identity(host_root, 1, started, "node")),
                (host, identity(host, host_root, started, "node")),
                (self_root, identity(self_root, 1, started, "node")),
                (self_pid, identity(self_pid, self_root, started, "node")),
            ]),
        };

        let scan = SCAN_FIXTURE
            .scope(fixture, inventory.terminal_orphans(&checkout, &checkout))
            .await
            .expect("orphan scan");

        let target_pids: Vec<u32> = scan.targets.iter().map(|p| p.pid).collect();
        assert_eq!(target_pids, vec![c1, r1, gc2, c2b, c2a, r2]);
        assert!(scan.targets.iter().all(|p| p.provider.is_none()));
        assert_eq!(scan.targets[0].root, r1);
        assert_eq!(scan.targets[2].root, r2);

        let retained_pids: Vec<u32> = scan.retained.iter().map(|p| p.pid).collect();
        assert_eq!(retained_pids, vec![ret_root, ret_child]);
        assert!(scan.retained.iter().all(|p| p.provider.is_none()));
    }

    #[tokio::test]
    async fn terminal_orphans_preserves_runtime_and_pid_reuse_errors() {
        let directory = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir()
            .expect("checkout");
        let checkout = directory.path().canonicalize().expect("canonical checkout");
        let elsewhere = Path::new("/elsewhere");
        let base = fixture_base_pid();
        let root = base + 10;

        let quiet = synthetic_inventory(&[(1, 0, Some(elsewhere))], None);
        assert_eq!(
            quiet
                .terminal_orphans(&checkout, &checkout)
                .await
                .expect("quiet scan without runtime"),
            OrphanScan::default()
        );

        let missing_runtime =
            synthetic_inventory(&[(1, 0, Some(elsewhere)), (root, 1, Some(&checkout))], None);
        assert!(matches!(
            missing_runtime.terminal_orphans(&checkout, &checkout).await,
            Err(HostError::Uncertain)
        ));

        let with_runtime = synthetic_inventory(
            &[(1, 0, Some(elsewhere)), (root, 1, Some(&checkout))],
            Some(base + 99),
        );
        let started = "Thu Nov 26 09:56:51 2026";
        let reused_started = "Thu Nov 26 09:56:52 2026";
        let pid_reuse = ScanFixture {
            observed: start_epoch(reused_started).expect("epoch") + 10,
            created: 0,
            lines: BTreeMap::from([(
                root,
                evidence(started, "/usr/local/bin/node", &checkout.to_string_lossy()),
            )]),
            identities: BTreeMap::from([(root, identity(root, 1, reused_started, "node"))]),
        };
        assert!(matches!(
            SCAN_FIXTURE
                .scope(
                    pid_reuse,
                    with_runtime.terminal_orphans(&checkout, &checkout),
                )
                .await,
            Err(HostError::Uncertain)
        ));
    }

    #[tokio::test]
    async fn terminal_orphans_skips_young_process_and_sweeps_the_rest() {
        let directory = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir()
            .expect("checkout");
        let checkout = directory.path().canonicalize().expect("canonical checkout");
        let elsewhere = Path::new("/elsewhere");
        let base = fixture_base_pid();
        let host = base + 99;
        let (old_root, old_child) = (base + 10, base + 11);
        let young_root = base + 20;
        let (mixed_root, young_child) = (base + 30, base + 31);
        let retained_root = base + 40;

        let inventory = synthetic_inventory(
            &[
                (1, 0, Some(elsewhere)),
                (old_root, 1, Some(&checkout)),
                (old_child, old_root, Some(&checkout)),
                (young_root, 1, Some(&checkout)),
                (mixed_root, 1, Some(&checkout)),
                (young_child, mixed_root, Some(&checkout)),
                (retained_root, 1, Some(&checkout)),
            ],
            Some(host),
        );

        let settled_at = "Thu Nov 26 09:56:51 2026";
        let young_at = "Thu Nov 26 09:57:00 2026";
        let observed = start_epoch(young_at).expect("epoch") + 1;
        let own_args = format!("node {}/node_modules/.bin/vite", checkout.display());
        let fixture = ScanFixture {
            observed,
            created: 0,
            lines: BTreeMap::from([
                (old_root, evidence(settled_at, "/bin/sh", "sh -c dev")),
                (
                    old_child,
                    evidence(settled_at, "/usr/local/bin/node", &own_args),
                ),
                (
                    young_root,
                    evidence(young_at, "/usr/local/bin/node", &own_args),
                ),
                (mixed_root, evidence(settled_at, "/bin/sh", "sh -c dev")),
                (
                    young_child,
                    evidence(young_at, "/usr/local/bin/node", &own_args),
                ),
                (
                    retained_root,
                    evidence(settled_at, "/usr/bin/limactl", "limactl hostagent"),
                ),
            ]),
            identities: BTreeMap::from([
                (old_root, identity(old_root, 1, settled_at, "sh")),
                (old_child, identity(old_child, old_root, settled_at, "node")),
                (young_root, identity(young_root, 1, young_at, "node")),
                (mixed_root, identity(mixed_root, 1, settled_at, "sh")),
                (
                    young_child,
                    identity(young_child, mixed_root, young_at, "node"),
                ),
                (
                    retained_root,
                    identity(retained_root, 1, settled_at, "limactl"),
                ),
            ]),
        };

        let scan = SCAN_FIXTURE
            .scope(fixture, inventory.terminal_orphans(&checkout, &checkout))
            .await
            .expect("orphan scan");

        let target_pids: Vec<u32> = scan.targets.iter().map(|p| p.pid).collect();
        assert_eq!(target_pids, vec![old_child, old_root]);
        let retained_pids: Vec<u32> = scan.retained.iter().map(|p| p.pid).collect();
        assert_eq!(retained_pids, vec![mixed_root, retained_root]);
    }

    #[tokio::test]
    async fn terminal_helpers_orders_provider_descendants_and_excludes_non_providers_and_self() {
        let directory = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir()
            .expect("checkout");
        let checkout = directory.path().canonicalize().expect("canonical checkout");
        let elsewhere = Path::new("/elsewhere");
        let base = fixture_base_pid();
        let server = base + 1;
        let provider = base + 10;
        let non_provider = base + 20;
        let self_pid = std::process::id();
        let (h1, h1_child) = (base + 11, base + 16);
        let (h2, h2_a, h2_b, h2_gc) = (base + 12, base + 13, base + 14, base + 15);
        let (old_root, old_child) = (base + 17, base + 18);
        let self_root = base + 19;
        let retained_helper = base + 21;

        let inventory = synthetic_inventory(
            &[
                (1, 0, Some(elsewhere)),
                (server, 1, Some(elsewhere)),
                (provider, server, Some(elsewhere)),
                (non_provider, server, Some(elsewhere)),
                (h2, provider, Some(&checkout)),
                (h2_b, h2, Some(&checkout)),
                (h2_a, h2, Some(&checkout)),
                (h2_gc, h2_a, Some(&checkout)),
                (h1, provider, Some(&checkout)),
                (h1_child, h1, Some(&checkout)),
                (old_root, provider, Some(&checkout)),
                (old_child, old_root, Some(&checkout)),
                (self_root, provider, Some(&checkout)),
                (self_pid, self_root, Some(&checkout)),
                (retained_helper, non_provider, Some(&checkout)),
            ],
            Some(server),
        );

        let created_time = "Thu Nov 26 09:56:50 2026";
        let after_checkout = "Thu Nov 26 09:56:51 2026";
        let created = start_epoch(created_time).expect("created epoch");
        let observed = start_epoch(after_checkout).expect("observed epoch") + 10;
        let fixture = ScanFixture {
            observed,
            created,
            lines: BTreeMap::from([
                (
                    provider,
                    evidence(
                        created_time,
                        "/usr/local/bin/codex",
                        "/usr/local/bin/codex app-server",
                    ),
                ),
                (
                    non_provider,
                    evidence(created_time, "/usr/bin/limactl", "limactl hostagent"),
                ),
            ]),
            identities: BTreeMap::from([
                (h1, identity(h1, provider, after_checkout, "node")),
                (h1_child, identity(h1_child, h1, after_checkout, "mcp")),
                (h2, identity(h2, provider, after_checkout, "node")),
                (h2_a, identity(h2_a, h2, after_checkout, "worker")),
                (h2_b, identity(h2_b, h2, after_checkout, "worker")),
                (h2_gc, identity(h2_gc, h2_a, after_checkout, "child")),
                (old_root, identity(old_root, provider, created_time, "node")),
                (
                    old_child,
                    identity(old_child, old_root, after_checkout, "mcp"),
                ),
                (
                    self_root,
                    identity(self_root, provider, after_checkout, "node"),
                ),
                (
                    self_pid,
                    identity(self_pid, self_root, after_checkout, "test"),
                ),
                (
                    retained_helper,
                    identity(retained_helper, non_provider, after_checkout, "qemu"),
                ),
            ]),
        };

        let roots = vec![checkout.clone()];
        let targets = SCAN_FIXTURE
            .scope(fixture, inventory.terminal_helpers(&roots, &checkout))
            .await
            .expect("helper scan");

        let target_pids: Vec<u32> = targets.iter().map(|p| p.pid).collect();
        assert_eq!(target_pids, vec![h1_child, h1, h2_gc, h2_b, h2_a, h2]);
        assert!(targets.iter().all(|p| p.provider == Some(provider)));
        assert_eq!(targets[0].root, h1);
        assert_eq!(targets[2].root, h2);
    }

    #[test]
    fn descendant_tree_excludes_host_and_self_and_orders_levels_deterministically() {
        let base = fixture_base_pid();
        let host = base + 50;
        let self_pid = std::process::id();
        let inventory = synthetic_inventory(
            &[
                (base + 1, 1, None),
                (base + 3, base + 1, None),
                (base + 2, base + 1, None),
                (base + 4, base + 2, None),
                (base + 10, 1, None),
                (host, base + 10, None),
                (base + 20, 1, None),
                (self_pid, base + 20, None),
            ],
            Some(host),
        );

        assert_eq!(
            inventory.descendant_tree(base + 1, host),
            Some(vec![base + 1, base + 2, base + 3, base + 4])
        );
        assert_eq!(inventory.descendant_tree(base + 10, host), None);
        assert_eq!(inventory.descendant_tree(base + 20, host), None);
    }
}
