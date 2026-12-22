use nucleus_core::{
    Action, Answer, Authority, CallbackCredential, CheckState, CloseWorkspace, Command,
    CommandError, Entry, Forge, Head, Host, Identity, Launch, LaunchInputs, Observation, Observed,
    Phase, PreStartCancelled, PullRequest, Question, QueuePriority, Repair, Report, ReportArtifact,
    RetainedThread, Review, Role, Run, RunState, Task, Verdict, WaitReason, WorkflowRunRef,
    Workspace, decide,
};

const SEED: [u8; 32] = [7; 32];

fn sha(digit: char) -> Head {
    digit.to_string().repeat(40).parse().expect("test SHA")
}

fn pr(digit: char) -> PullRequest {
    PullRequest {
        url: "https://github.com/example/fixture/pull/1".into(),
        head: sha(digit),
    }
}

fn task(entry: Entry) -> Task {
    Task::new(
        Identity {
            id: "task-1".into(),
            reference: "fixture#1".into(),
            repository: "example/fixture".into(),
            base: "main".into(),
            entry,
            origin_thread: None,
        },
        "Add the greeting".into(),
        (entry == Entry::ReviewEntry).then(|| pr('a')),
    )
}

fn observation() -> Observation {
    Observation {
        host: Observed::Unknown,
        forge: Observed::Unknown,
        workspace: Observed::Unknown,
    }
}

fn open(digit: char, checks: CheckState) -> Observation {
    Observation {
        forge: Observed::Known(Forge::Open {
            pr: pr(digit),
            checks,
        }),
        workspace: Observed::Known(Workspace::Clean(sha(digit))),
        ..observation()
    }
}

fn merged(digit: char, workspace: Workspace) -> Observation {
    Observation {
        forge: Observed::Known(Forge::Merged {
            pr: pr(digit),
            commit: sha('f'),
        }),
        workspace: Observed::Known(workspace),
        ..observation()
    }
}

fn host(task: &Task, observation: Observation, state: RunState) -> Observation {
    Observation {
        host: Observed::Known(Host::Current {
            instance: task.run().expect("bound run").launch().instance.clone(),
            state,
        }),
        ..observation
    }
}

fn retained(observation: Observation, thread: &str, state: RetainedThread) -> Observation {
    Observation {
        host: Observed::Known(Host::Retained {
            thread: thread.into(),
            state,
        }),
        ..observation
    }
}

fn start(
    task: &mut Task,
    obs: &Observation,
    role: Role,
    thread: &str,
    input: &str,
) -> CallbackCredential {
    let bearer = task
        .reserve_grouped_launch(
            obs,
            LaunchInputs {
                scratch: None,
                thread: thread.into(),
                started_at: 1,
                input: input.into(),
            },
            &SEED,
            None,
            "fixture-group".into(),
        )
        .expect("reserve launch");
    assert_eq!(task.run().expect("bound run").launch().role, role);
    bearer
}

fn instance(task: &Task) -> String {
    task.run().expect("bound run").launch().instance.clone()
}

fn report(task: &mut Task, bearer: &CallbackCredential, value: Report) {
    task.record_report(&instance(task), bearer.as_bytes(), value)
        .expect("record report");
}

/// The serialized worker callback, with prose that claims a code change.
fn work_wire(digit: char, code_changed: Option<bool>) -> serde_json::Value {
    let mut wire = serde_json::json!({"work": {
        "url": pr(digit).url, "head": sha(digit),
        "summary": "Published the requested code fix.",
    }});
    if let Some(code_changed) = code_changed {
        wire["work"]["code_changed"] = code_changed.into();
    }
    wire
}

fn declared_work(digit: char, code_changed: Option<bool>) -> Report {
    serde_json::from_value(work_wire(digit, code_changed)).expect("work callback")
}

/// Rewrite an accepted report as a stored one that intake would now refuse.
fn stored_with_declaration(task: &Task, code_changed: Option<bool>) -> Task {
    let mut stored = serde_json::to_value(task).expect("store task");
    let work = &mut stored["run"]["report"]["work"];
    assert_eq!(work["code_changed"], false);
    match code_changed {
        Some(code_changed) => work["code_changed"] = code_changed.into(),
        None => {
            work.as_object_mut()
                .expect("work report")
                .remove("code_changed");
        }
    }
    serde_json::from_value(stored).expect("restore task")
}

/// Round-trip the task through its stored form.
fn restored(task: &Task) -> Task {
    serde_json::from_value(serde_json::to_value(task).expect("store task")).expect("restore task")
}

fn operator() -> Authority {
    Authority::Operator {
        actor: "operator".into(),
    }
}

fn planner() -> Authority {
    Authority::Planner {
        actor: "fixture-planner".into(),
    }
}

fn working() -> (Task, Observation) {
    let mut task = task(Entry::Brief);
    assert_eq!(
        task.reconcile(&observation()),
        Action::Advance(Phase::Working)
    );
    let obs = Observation {
        workspace: Observed::Known(Workspace::Absent),
        ..observation()
    };
    (task, obs)
}

fn ready_for_merge() -> Task {
    let (task, obs) = working();
    finish_review(task, &obs)
}

fn finish_review(mut task: Task, obs: &Observation) -> Task {
    assert_eq!(
        decide(&task, obs),
        Action::Launch {
            role: Role::Worker,
            via: Launch::Create
        }
    );
    let bearer = start(&mut task, obs, Role::Worker, "worker", "work-1");
    report(&mut task, &bearer, Report::Work(pr('a').into()));
    let review = open('a', CheckState::Pending);
    let ended = host(&task, review.clone(), RunState::Ended);
    assert_eq!(task.reconcile(&ended), Action::Advance(Phase::Reviewing));
    let bearer = start(&mut task, &review, Role::Reviewer, "reviewer", "review-1");
    report(
        &mut task,
        &bearer,
        Report::Review {
            head: sha('a'),
            decision: Review::Approve,
            summary: "Matches brief".into(),
            finding_titles: Vec::new(),
            no_code_defect: false,
        },
    );
    let ended = host(&task, review, RunState::Ended);
    assert_eq!(task.reconcile(&ended), Action::Advance(Phase::Merging));
    task
}

#[test]
fn a_brief_merge_hold_allows_work_and_review_then_requires_its_owner_to_release() {
    let brief = "---\nqueue:\n  complexity: low\n  mergeHold: true\n  mergeHoldReason: '  Check release evidence  '\n---\nPublish the reviewed candidate.";
    let policy = nucleus_core::profiles::BriefPolicy::submitted(brief).unwrap();
    let mut task = Task::new(task(Entry::Brief).identity().clone(), brief.into(), None);
    task.set_brief_merge_hold(policy.merge_hold_reason(), &planner(), false, 123)
        .unwrap();
    // A brief amendment can change the hold only before merging starts.
    let queued = task.clone();
    let obs = Observation {
        workspace: Observed::Known(Workspace::Absent),
        ..observation()
    };
    assert_eq!(task.reconcile(&obs), Action::Advance(Phase::Working));
    let mut task = finish_review(task, &obs);
    let ready = open('a', CheckState::Ready);
    assert_eq!(
        decide(&task, &open('a', CheckState::Pending)),
        Action::Wait(WaitReason::ChecksPending)
    );
    assert_eq!(decide(&task, &ready), Action::Wait(WaitReason::MergeHold));
    let mut external = task.clone();
    assert_eq!(
        external.reconcile(&merged('a', Workspace::Clean(sha('a')))),
        Action::Advance(Phase::Closing)
    );
    let other = Authority::Planner {
        actor: "other".into(),
    };
    assert_eq!(
        task.command(Command::Release, &other, &ready),
        Err(CommandError::MergeHoldOwner)
    );
    // The service's responsible-planner finding passes another planner's hold.
    assert!(task.merge_hold_needs_task_planner(&other));
    let mut successor = queued.clone();
    successor
        .set_brief_merge_hold(Some("Check the new candidate"), &other, true, 456)
        .unwrap();
    let changed = successor.merge_hold().unwrap();
    assert_eq!(changed.actor.as_deref(), Some("other"));
    assert!(!successor.merge_hold_needs_task_planner(&other));
    assert_eq!(
        successor.command(Command::Release, &planner(), &ready),
        Err(CommandError::MergeHoldOwner)
    );
    successor.command(Command::Release, &other, &ready).unwrap();
    assert_eq!(successor.merge_hold(), None);
    let mut successor = task.clone();
    successor
        .command_as(Command::Release, &other, true, &ready)
        .unwrap();
    assert_eq!(successor.merge_hold(), None);
    let mut operator_held = queued;
    let operator = Authority::Operator {
        actor: "operator".into(),
    };
    operator_held
        .set_brief_merge_hold(Some("Operator check"), &operator, false, 789)
        .unwrap();
    for caller in [planner(), other] {
        assert!(!operator_held.merge_hold_needs_task_planner(&caller));
        assert_eq!(
            operator_held.command_as(Command::Release, &caller, true, &ready),
            Err(CommandError::MergeHoldOwner)
        );
        assert_eq!(
            operator_held.set_brief_merge_hold(None, &caller, true, 790),
            Err(CommandError::MergeHoldOwner)
        );
    }
    task.command(Command::Hold("Pause the task".into()), &planner(), &ready)
        .unwrap();
    assert_eq!(decide(&task, &ready), Action::Wait(WaitReason::Hold));
    task.command(Command::Release, &planner(), &ready).unwrap();
    assert_eq!(decide(&task, &ready), Action::Wait(WaitReason::MergeHold));
    let mut task: Task = serde_json::from_value(serde_json::to_value(task).unwrap()).unwrap();
    let hold = task.merge_hold().unwrap();
    assert_eq!(hold.reason, "Check release evidence");
    assert_eq!(hold.since_ms, Some(123));
    task.command(Command::Release, &planner(), &ready).unwrap();
    assert_eq!(decide(&task, &ready), Action::Merge { head: sha('a') });
    assert_eq!(
        decide(&task, &open('b', CheckState::Ready)),
        Action::Advance(Phase::Reviewing)
    );
}

#[test]
fn delegated_operator_merge_hold_release_and_amend_require_owner_and_identity() {
    let brief = "---\nqueue:\n  complexity: low\n  mergeHold: true\n  mergeHoldReason: Operator check\n---\nPublish the reviewed candidate.";
    let mut task = Task::new(task(Entry::Brief).identity().clone(), brief.into(), None);
    let operator = Authority::Operator {
        actor: "operator".into(),
    };
    task.set_brief_merge_hold(Some("Operator check"), &operator, false, 789)
        .unwrap();
    let hold_id = task.merge_hold().unwrap().identity();
    assert!(hold_id.starts_with("mh_"));

    // Wrong hold identity is refused.
    assert_eq!(
        task.release_operator_merge_hold("mh_wrong"),
        Err(CommandError::MergeHoldIdentityMismatch)
    );
    assert_eq!(
        task.set_delegated_brief_merge_hold("mh_wrong", None, 790),
        Err(CommandError::MergeHoldIdentityMismatch)
    );

    // Delegated release leaves standard task hold intact.
    let mut with_dispatch_hold = task.clone();
    with_dispatch_hold
        .command(
            Command::Hold("Pause dispatch".into()),
            &operator,
            &observation(),
        )
        .unwrap();
    with_dispatch_hold
        .release_operator_merge_hold(&hold_id)
        .unwrap();
    assert_eq!(with_dispatch_hold.merge_hold(), None);
    assert_eq!(
        with_dispatch_hold.hold().map(|h| h.reason.as_str()),
        Some("Pause dispatch")
    );

    // Delegated amendment preserves operator ownership and mints a new hold identity.
    let mut amended = task.clone();
    amended
        .set_delegated_brief_merge_hold(&hold_id, Some("Updated operator reason"), 800)
        .unwrap();
    let next_hold = amended.merge_hold().unwrap();
    assert_eq!(next_hold.by, Some(nucleus_core::HoldBy::Operator));
    assert_eq!(next_hold.actor.as_deref(), Some("operator"));
    assert_eq!(next_hold.reason, "Updated operator reason");
    let next_hold_id = next_hold.identity();
    assert_ne!(next_hold_id, hold_id);

    // Ordinary planner release/amend on the replacement hold is still refused.
    assert_eq!(
        amended.command_as(Command::Release, &planner(), true, &observation()),
        Err(CommandError::MergeHoldOwner)
    );
    assert_eq!(
        amended.set_brief_merge_hold(None, &planner(), true, 801),
        Err(CommandError::MergeHoldOwner)
    );

    // Planner-owned merge hold is refused by delegated operator-hold release/amend.
    let mut planner_held = Task::new(task.identity().clone(), brief.into(), None);
    planner_held
        .set_brief_merge_hold(Some("Planner check"), &planner(), false, 802)
        .unwrap();
    let planner_hold_id = planner_held.merge_hold().unwrap().identity();
    assert_eq!(
        planner_held.release_operator_merge_hold(&planner_hold_id),
        Err(CommandError::MergeHoldNotOperatorOwned)
    );
    assert_eq!(
        planner_held.set_delegated_brief_merge_hold(&planner_hold_id, None, 803),
        Err(CommandError::MergeHoldNotOperatorOwned)
    );

    // Cancelled (terminal) task refuses release.
    let mut cancelled = task;
    cancelled
        .command(Command::Cancel, &operator, &observation())
        .unwrap();
    assert_eq!(
        cancelled.release_operator_merge_hold(&hold_id),
        Err(CommandError::MergeHoldTerminal)
    );
}

#[test]
fn approved_head_merges_and_only_a_published_clean_checkout_is_removed() {
    let mut task = ready_for_merge();
    assert_eq!(
        decide(&task, &observation()),
        Action::Wait(WaitReason::ForgeUnknown)
    );
    assert_eq!(
        decide(&task, &open('a', CheckState::Unknown)),
        Action::Wait(WaitReason::ForgeUnknown)
    );
    assert_eq!(
        decide(&task, &open('a', CheckState::Pending)),
        Action::Wait(WaitReason::ChecksPending)
    );
    assert_eq!(
        decide(&task, &open('a', CheckState::Blocked)),
        Action::Ask(Question::Repair(Repair::MergeBlocked))
    );
    assert_eq!(
        decide(&task, &open('a', CheckState::Ready)),
        Action::Merge { head: sha('a') }
    );
    let blocked = open('a', CheckState::Blocked);
    assert_eq!(
        task.reconcile(&blocked),
        Action::Ask(Question::Repair(Repair::MergeBlocked))
    );
    for unchanged in [blocked, open('a', CheckState::Unknown), observation()] {
        assert_eq!(
            task.reconcile(&unchanged),
            Action::Wait(WaitReason::Question)
        );
    }
    let pending = open('a', CheckState::Pending);
    assert_eq!(task.reconcile(&pending), Action::Advance(Phase::Merging));
    assert_eq!(task.question(), None);
    assert_eq!(
        decide(&task, &pending),
        Action::Wait(WaitReason::ChecksPending)
    );

    let clean = merged('a', Workspace::Clean(sha('a')));
    assert_eq!(task.reconcile(&clean), Action::Advance(Phase::Closing));
    assert_eq!(
        decide(&task, &clean),
        Action::Close {
            commit: sha('f'),
            workspace: CloseWorkspace::RemoveClean { head: sha('a') },
        }
    );
    assert!(!task.finish_close(&clean));
    assert_eq!(
        decide(
            &task,
            &Observation {
                workspace: Observed::Unknown,
                ..clean
            }
        ),
        Action::Wait(WaitReason::WorkspaceUnknown)
    );
    assert_eq!(
        task.reconcile(&open('a', CheckState::Ready)),
        Action::Ask(Question::Repair(Repair::MergeUnconfirmed))
    );
    assert_eq!(
        task.reconcile(&observation()),
        Action::Wait(WaitReason::Question)
    );
    assert_eq!(
        task.reconcile(&merged('a', Workspace::Clean(sha('a')))),
        Action::Advance(Phase::Closing)
    );
    assert_eq!(task.question(), None);
    for workspace in [Workspace::Dirty, Workspace::Clean(sha('b'))] {
        let retained = merged('a', workspace);
        assert_eq!(
            decide(&task, &retained),
            Action::Close {
                commit: sha('f'),
                workspace: CloseWorkspace::Retain
            }
        );
        assert!(task.clone().finish_close(&retained));
    }
    assert!(task.finish_close(&merged('a', Workspace::Absent)));
    assert_eq!(task.phase(), Phase::Done);
    assert_eq!(decide(&task, &observation()), Action::Nothing);
}

#[test]
fn a_replaced_head_never_inherits_approval_and_keeps_the_reviewer() {
    let mut task = ready_for_merge();
    let new_head = open('b', CheckState::Ready);
    assert_eq!(
        task.command(Command::Move(Phase::Merging), &planner(), &new_head),
        Err(CommandError::HeadChanged)
    );
    assert_eq!(task.reconcile(&new_head), Action::Advance(Phase::Reviewing));
    assert_eq!(task.pull_request(), Some(&pr('b')));
    assert_eq!(task.threads().get(Role::Reviewer), Some("reviewer"));
    assert_eq!(
        decide(&task, &new_head),
        Action::Wait(WaitReason::HostUnknown)
    );
    assert_eq!(
        decide(
            &task,
            &retained(new_head.clone(), "other", RetainedThread::Queueable)
        ),
        Action::Wait(WaitReason::HostUnknown)
    );
    assert_eq!(
        decide(
            &task,
            &retained(new_head.clone(), "reviewer", RetainedThread::Queueable)
        ),
        Action::Launch {
            role: Role::Reviewer,
            via: Launch::Continue {
                thread: "reviewer".into()
            }
        }
    );
    let gone = retained(new_head, "reviewer", RetainedThread::Gone);
    assert_eq!(
        decide(&task, &gone),
        Action::Launch {
            role: Role::Reviewer,
            via: Launch::Create
        }
    );
    start(&mut task, &gone, Role::Reviewer, "replacement", "review-2");
    assert_eq!(task.threads().get(Role::Reviewer), Some("reviewer"));
    task.record_send(&instance(&task), 1)
        .expect("possible send");
    assert_eq!(task.threads().get(Role::Reviewer), Some("replacement"));
}

#[test]
fn discarding_an_unsent_review_keeps_only_an_established_thread() {
    let mut task = task(Entry::ReviewEntry);
    let open = open('a', CheckState::Ready);
    let missing = Observation {
        workspace: Observed::Known(Workspace::Absent),
        ..open.clone()
    };
    start(
        &mut task,
        &open,
        Role::Reviewer,
        "provisional",
        "unsent create",
    );
    assert_eq!(task.reconcile(&missing), Action::Advance(Phase::Reviewing));
    assert!(task.run().is_none());
    assert_eq!(task.threads().get(Role::Reviewer), None);
    assert_eq!(
        decide(&task, &missing),
        Action::Wait(WaitReason::WorkspaceUnknown)
    );

    start(
        &mut task,
        &open,
        Role::Reviewer,
        "established",
        "first send",
    );
    task.record_send(&instance(&task), 1)
        .expect("possible send");
    task.command(Command::Move(Phase::Reviewing), &planner(), &open)
        .expect("revoke");
    let ended = host(&task, open.clone(), RunState::Ended);
    assert_eq!(task.reconcile(&ended), Action::Advance(Phase::Reviewing));
    let idle = retained(open, "established", RetainedThread::Queueable);
    start(
        &mut task,
        &idle,
        Role::Reviewer,
        "established",
        "unsent continuation",
    );
    assert_eq!(task.reconcile(&missing), Action::Advance(Phase::Reviewing));
    assert!(task.run().is_none());
    assert_eq!(task.threads().get(Role::Reviewer), Some("established"));
}

#[test]
fn a_stale_review_report_refreshes_the_head_without_applying_a_verdict() {
    let mut task = task(Entry::ReviewEntry);
    let bearer = start(
        &mut task,
        &open('a', CheckState::Ready),
        Role::Reviewer,
        "reviewer",
        "review-1",
    );
    report(
        &mut task,
        &bearer,
        Report::Review {
            head: sha('a'),
            decision: Review::Approve,
            summary: "Reviewed".into(),
            finding_titles: Vec::new(),
            no_code_defect: false,
        },
    );
    let changed = host(&task, open('b', CheckState::Ready), RunState::Running);
    assert_eq!(task.reconcile(&changed), Action::Advance(Phase::Reviewing));
    assert_eq!(task.pull_request(), Some(&pr('b')));
    assert_eq!(task.verdict(), None);
}

#[test]
fn changes_continue_the_worker_and_review_the_new_head() {
    let (mut task, obs) = working();
    let bearer = start(&mut task, &obs, Role::Worker, "worker", "work-1");
    report(&mut task, &bearer, Report::Work(pr('a').into()));
    let review = open('a', CheckState::Ready);
    assert_eq!(task.reconcile(&review), Action::Advance(Phase::Reviewing));
    let bearer = start(&mut task, &review, Role::Reviewer, "reviewer", "review-1");
    report(
        &mut task,
        &bearer,
        Report::Review {
            head: sha('a'),
            decision: Review::Changes,
            summary: "Add handling for empty input".into(),
            finding_titles: Vec::new(),
            no_code_defect: false,
        },
    );
    assert_eq!(task.reconcile(&review), Action::Advance(Phase::Working));
    let worker = retained(review.clone(), "worker", RetainedThread::Queueable);
    assert_eq!(
        decide(&task, &worker),
        Action::Launch {
            role: Role::Worker,
            via: Launch::Continue {
                thread: "worker".into()
            }
        }
    );
    let bearer = start(&mut task, &worker, Role::Worker, "worker", "work-2");
    report(&mut task, &bearer, Report::Work(pr('b').into()));
    let revision = open('b', CheckState::Ready);
    let ended = host(&task, revision.clone(), RunState::Ended);
    assert_eq!(task.reconcile(&ended), Action::Advance(Phase::Reviewing));
    assert_eq!(
        decide(
            &task,
            &retained(revision, "reviewer", RetainedThread::Queueable)
        ),
        Action::Launch {
            role: Role::Reviewer,
            via: Launch::Continue {
                thread: "reviewer".into()
            }
        }
    );
    assert_eq!(task.question(), None);
}

#[test]
fn uncertain_or_blocked_host_observations_do_not_spend_attempts() {
    let (mut task, obs) = working();
    assert_eq!(
        decide(&task, &observation()),
        Action::Wait(WaitReason::WorkspaceUnknown)
    );
    start(&mut task, &obs, Role::Worker, "worker", "work-1");
    assert_eq!(task.reconcile(&obs), Action::Wait(WaitReason::HostUnknown));
    let retry = host(&task, obs.clone(), RunState::ReadyToSend);
    assert_eq!(
        task.reconcile(&retry),
        Action::Launch {
            role: Role::Worker,
            via: Launch::SendPrepared
        }
    );
    assert_eq!(
        task.run().expect("reserved").launch().instance,
        "task-task-1-run-1"
    );
    for (state, reason) in [
        (RunState::Starting, WaitReason::Starting),
        (RunState::Running, WaitReason::Running),
        (
            RunState::IdleWithoutTerminalRun,
            WaitReason::IdleWithoutTerminalRun,
        ),
        (RunState::Permission, WaitReason::Permission),
        (RunState::Input, WaitReason::Input),
    ] {
        assert_eq!(
            task.reconcile(&host(&task, obs.clone(), state)),
            Action::Wait(reason)
        );
    }
    assert_eq!(task.attempts(), 0);
}

#[test]
fn three_confirmed_failures_open_one_question_and_retry_reuses_the_thread() {
    let (mut task, obs) = working();
    start(&mut task, &obs, Role::Worker, "worker", "work-1");
    let rejected = host(&task, obs.clone(), RunState::Rejected);
    assert_eq!(task.reconcile(&rejected), Action::Relaunch(Role::Worker));
    assert_eq!(task.attempts(), 1);
    let idle = retained(obs.clone(), "worker", RetainedThread::Queueable);
    start(&mut task, &idle, Role::Worker, "worker", "work-2");
    task.record_send(&instance(&task), 2).unwrap();
    let rejected = host(&task, obs.clone(), RunState::Rejected);
    assert_eq!(task.reconcile(&rejected), Action::Relaunch(Role::Worker));
    assert_eq!(task.attempts(), 2);
    start(&mut task, &idle, Role::Worker, "worker", "work-3");
    let gone = host(&task, obs, RunState::Gone);
    assert_eq!(
        task.reconcile(&gone),
        Action::Ask(Question::Retry { role: Role::Worker })
    );
    assert_eq!(task.attempts(), 3);
    assert_eq!(task.reconcile(&idle), Action::Wait(WaitReason::Question));
    task.command(Command::Answer(Answer::Retry), &planner(), &idle)
        .expect("retry");
    assert_eq!(task.attempts(), 0);
    assert_eq!(
        decide(&task, &idle),
        Action::Launch {
            role: Role::Worker,
            via: Launch::Continue {
                thread: "worker".into()
            }
        }
    );
}

#[test]
fn provider_limits_use_the_role_attempt_budget_and_survive_reopen() {
    let (mut task, mut obs) = working();
    for attempt in 0..3 {
        start(
            &mut task,
            &obs,
            Role::Worker,
            "worker",
            &format!("work-{attempt}"),
        );
        task.record_send(&instance(&task), 2).unwrap();
        let cause = "Provider usage limit for fixture. Reset at 2099-01-01T00:00:00Z.";
        obs.host = Observed::Known(Host::ProviderLimited {
            instance: instance(&task),
            cause: cause.into(),
        });
        let action = task.reconcile(&obs);
        assert_eq!(
            action,
            if attempt < 2 {
                Action::Relaunch(Role::Worker)
            } else {
                Action::Ask(Question::Retry { role: Role::Worker })
            }
        );
        task = serde_json::from_value(serde_json::to_value(&task).unwrap()).unwrap();
        assert_eq!(task.threads().last_provider_limit.as_deref(), Some(cause));
        obs = retained(obs, "worker", RetainedThread::Queueable);
    }
    assert_eq!(task.attempts(), 3);
}

#[test]
fn a_worker_without_a_report_can_recover_its_first_pr() {
    let (mut task, workspace) = working();
    let no_pr = Observation {
        forge: Observed::Known(Forge::Absent),
        ..workspace
    };
    start(&mut task, &no_pr, Role::Worker, "worker", "initial work");
    let first_pr = host(&task, open('a', CheckState::Ready), RunState::Ended);
    assert_eq!(task.reconcile(&first_pr), Action::RemindReport);
    let credential = remind(&mut task, &first_pr, "worker");
    report(&mut task, &credential, Report::Work(pr('a').into()));
    let reported = host(&task, open('a', CheckState::Ready), RunState::Ended);
    assert_eq!(task.reconcile(&reported), Action::Advance(Phase::Reviewing));
    assert_eq!(task.attempts(), 0);
    assert_eq!(task.pull_request(), Some(&pr('a')));
    assert_eq!(task.question(), None);
}

#[test]
fn the_first_pr_seen_between_worker_runs_resets_the_next_launch() {
    let (mut task, no_pr) = working();
    start(&mut task, &no_pr, Role::Worker, "worker", "initial work");
    task.record_send(&instance(&task), 2).unwrap();
    let ended = host(&task, no_pr, RunState::Gone);
    assert_eq!(task.reconcile(&ended), Action::Relaunch(Role::Worker));
    assert_eq!(task.attempts(), 1);

    let first_pr = retained(
        open('a', CheckState::Ready),
        "worker",
        RetainedThread::Queueable,
    );
    assert_eq!(task.reconcile(&first_pr), Action::Advance(Phase::Working));
    assert_eq!(task.attempts(), 0);
    assert_eq!(task.pull_request(), Some(&pr('a')));
    start(
        &mut task,
        &first_pr,
        Role::Worker,
        "worker",
        "first PR work",
    );
    assert_eq!(
        task.run().expect("bound run").launch().label,
        format!("task-task-1-working-{}-0", sha('a'))
    );
}

#[test]
fn revocation_is_reconciled_without_a_person_even_after_cancellation() {
    for (command, phase, stalled) in [
        (Command::Cancel, Phase::Cancelled, false),
        (Command::Cancel, Phase::Cancelled, true),
        (Command::Move(Phase::Working), Phase::Working, false),
    ] {
        let (mut task, obs) = working();
        start(&mut task, &obs, Role::Worker, "worker", "work-1");
        task.record_send(&instance(&task), 2).unwrap();
        let failed = host(&task, obs.clone(), RunState::Gone);
        task.reconcile(&failed);
        let idle = retained(obs.clone(), "worker", RetainedThread::Queueable);
        let bearer = start(&mut task, &idle, Role::Worker, "worker", "work-2");
        let old_instance = instance(&task);
        task.record_send(&old_instance, 3).unwrap();
        if stalled {
            task.revoke_stalled_run();
        }
        task.command(command, &planner(), &obs).expect("revoke");
        assert_eq!(task.phase(), phase);
        assert_eq!(task.attempts(), 0);
        assert!(task.run().expect("still bound").revoked());
        assert_eq!(
            task.record_report(
                &old_instance,
                bearer.as_bytes(),
                Report::Work(pr('a').into())
            ),
            Err(CommandError::InvalidReportCredential)
        );
        assert_eq!(task.reconcile(&obs), Action::Wait(WaitReason::Stopping));
        let running = host(&task, obs.clone(), RunState::Running);
        assert_eq!(task.reconcile(&running), Action::Wait(WaitReason::Stopping));
        assert_eq!(task.question(), None);
        let ended = host(&task, obs, RunState::Ended);
        if phase == Phase::Cancelled {
            assert_eq!(
                task.record_send(&old_instance, 4),
                Err(CommandError::LaunchNoLongerApplies)
            );
        }
        assert_eq!(task.reconcile(&ended), Action::Advance(phase));
        assert!(task.run().is_none());
        assert_eq!(task.threads().get(Role::Worker), Some("worker"));
        if phase == Phase::Cancelled {
            assert_eq!(decide(&task, &ended), Action::Nothing);
        } else {
            start(&mut task, &idle, Role::Worker, "worker", "work-3");
            assert_eq!(
                task.run().expect("fresh run").launch().instance,
                "task-task-1-run-3"
            );
        }
    }
}

#[test]
fn a_stored_question_cannot_be_answered_after_cancellation() {
    let (mut task, obs) = working();
    let bearer = start(&mut task, &obs, Role::Worker, "worker", "work-1");
    report(
        &mut task,
        &bearer,
        Report::Question {
            prompt: "Which spelling?".into(),
            options: vec!["UK".into(), "US".into()],
        },
    );
    let ended = host(&task, obs, RunState::Ended);
    assert!(matches!(task.reconcile(&ended), Action::Ask(_)));
    let mut stored = serde_json::to_value(&task).unwrap();
    stored["phase"] = serde_json::json!("cancelled");
    let mut cancelled: Task = serde_json::from_value(stored).unwrap();
    assert_eq!(
        cancelled.command(
            Command::Answer(Answer::Work("UK".into())),
            &planner(),
            &ended
        ),
        Err(CommandError::AnswerDoesNotMatch)
    );
    assert_eq!(cancelled.phase(), Phase::Cancelled);
    assert_eq!(cancelled.brief(), task.brief());
    assert_eq!(cancelled.reconcile(&ended), Action::Nothing);
}

#[test]
fn external_merge_acceptance_is_exact_and_entry_controls_authority() {
    let same_head = merged('a', Workspace::Dirty);
    let changed_head = merged('b', Workspace::Dirty);
    let operator = Authority::Operator {
        actor: "fixture-operator".into(),
    };
    for entry in [Entry::Brief, Entry::ReviewEntry] {
        let mut task = task(entry);
        if entry == Entry::Brief {
            task.reconcile(&observation());
        }
        assert_eq!(
            task.reconcile(&same_head),
            Action::Ask(Question::Accept { head: sha('a') })
        );
        assert_eq!(
            task.command(Command::Move(Phase::Done), &planner(), &same_head),
            Err(CommandError::MergeAuthorityRequired)
        );
        assert_eq!(
            task.command(
                Command::Answer(Answer::Accept {
                    head: sha('a'),
                    reason: " \n ".into()
                }),
                &operator,
                &same_head
            ),
            Err(CommandError::AcceptanceReasonRequired),
        );
        let answer = Command::Answer(Answer::Accept {
            head: sha('a'),
            reason: "Checked fixture".into(),
        });
        assert_eq!(
            task.command(answer.clone(), &planner(), &changed_head),
            Err(CommandError::AnswerDoesNotMatch)
        );
        let mut refreshed = task.clone();
        assert_eq!(
            refreshed.reconcile(&changed_head),
            Action::Advance(task.phase())
        );
        assert_eq!(refreshed.question(), None);
        assert_eq!(
            refreshed.reconcile(&changed_head),
            Action::Ask(Question::Accept { head: sha('b') })
        );
        if entry == Entry::ReviewEntry {
            assert_eq!(
                task.command(answer.clone(), &planner(), &same_head),
                Err(CommandError::OperatorRequired)
            );
            task.command(answer, &operator, &same_head)
                .expect("operator acceptance");
        } else {
            task.command(answer, &planner(), &same_head)
                .expect("planner acceptance");
        }
        assert!(
            matches!(task.verdict(), Some(Verdict::Accepted { head, .. }) if *head == sha('a'))
        );
        assert_eq!(task.reconcile(&same_head), Action::Advance(Phase::Closing));
        assert!(task.finish_close(&same_head));
    }
}

#[test]
fn an_authenticated_question_updates_the_brief_and_a_hold_survives_amendment() {
    let (mut task, obs) = working();
    task.command(Command::Hold("wait for copy".into()), &planner(), &obs)
        .expect("hold");
    task.command(
        Command::Amend("Add the English greeting".into()),
        &planner(),
        &obs,
    )
    .expect("amend");
    assert_eq!(decide(&task, &obs), Action::Wait(WaitReason::Hold));
    task.command(Command::Release, &planner(), &obs)
        .expect("release");
    let bearer = start(&mut task, &obs, Role::Worker, "worker", "work-1");
    let question = Report::Question {
        prompt: "Which spelling?".into(),
        options: vec!["UK".into(), "US".into()],
    };
    let prior_digest = task.brief().digest;
    report(&mut task, &bearer, question.clone());
    report(&mut task, &bearer, question);
    assert_eq!(
        task.record_report(
            &instance(&task),
            bearer.as_bytes(),
            Report::Work(pr('a').into())
        ),
        Err(CommandError::ReportAlreadyReceived)
    );
    let ended = host(&task, obs, RunState::Ended);
    assert!(matches!(
        task.reconcile(&ended),
        Action::Ask(Question::Work { .. })
    ));
    task.command(
        Command::Answer(Answer::Work("UK".into())),
        &planner(),
        &ended,
    )
    .expect("answer");
    assert!(task.brief().text.ends_with("UK"));
    assert_eq!(task.brief().version, 3);
    assert_ne!(task.brief().digest, prior_digest);
    assert_eq!(task.question(), None);
}

#[test]
fn dirty_review_is_a_planner_question_until_explicitly_moved() {
    let mut task = task(Entry::ReviewEntry);
    let clean = open('a', CheckState::Ready);
    let dirty = Observation {
        workspace: Observed::Known(Workspace::ReviewDirty {
            paths: " M source.rs\n?? new file.txt".into(),
            recovery: None,
        }),
        ..clean.clone()
    };
    let Action::Ask(Question::DirtyReview { paths, recovery }) = task.reconcile(&dirty) else {
        panic!("dirty review must ask the planner");
    };
    assert!(paths.contains("source.rs"));
    assert!(paths.contains("new file.txt"));
    assert_eq!(recovery, "nucleus move fixture#1 reviewing");
    assert_eq!(task.question().expect("dirty review").answer_form(), None);
    let error = task
        .command(
            Command::Answer(Answer::Work("retry".into())),
            &planner(),
            &dirty,
        )
        .expect_err("dirty review requires a move");
    assert_eq!(error, CommandError::DirtyReviewNeedsMove);
    assert!(error.to_string().contains("nucleus move REF reviewing"));
    assert_eq!(task.reconcile(&clean), Action::Wait(WaitReason::Question));
    task.command(Command::Move(Phase::Reviewing), &planner(), &clean)
        .expect("planner restarts review");
    assert_eq!(
        decide(&task, &clean),
        Action::Launch {
            role: Role::Reviewer,
            via: Launch::Create
        }
    );
}

#[test]
fn a_repaired_checkout_resolves_its_question_at_the_same_head() {
    let mut task = task(Entry::ReviewEntry);
    let ready = open('a', CheckState::Ready);
    let dirty = Observation {
        workspace: Observed::Known(Workspace::Dirty),
        ..ready.clone()
    };
    assert_eq!(
        task.reconcile(&dirty),
        Action::Ask(Question::Repair(Repair::WorkspaceHeadMismatch))
    );
    for unknown in [
        Observation {
            forge: Observed::Unknown,
            ..ready.clone()
        },
        Observation {
            workspace: Observed::Unknown,
            ..ready.clone()
        },
        Observation {
            workspace: Observed::Known(Workspace::Clean(sha('b'))),
            ..ready.clone()
        },
    ] {
        assert_eq!(task.reconcile(&unknown), Action::Wait(WaitReason::Question));
    }
    assert_eq!(task.reconcile(&ready), Action::Advance(Phase::Reviewing));
    assert_eq!(task.question(), None);
    assert_eq!(
        decide(&task, &ready),
        Action::Launch {
            role: Role::Reviewer,
            via: Launch::Create
        }
    );
}

#[test]
fn review_handoff_checks_workspace_and_credential_binding() {
    let mut task = task(Entry::ReviewEntry);
    let open = open('a', CheckState::Ready);
    for (workspace, action) in [
        (
            Observed::Unknown,
            Action::Wait(WaitReason::WorkspaceUnknown),
        ),
        (
            Observed::Known(Workspace::Dirty),
            Action::Ask(Question::Repair(Repair::WorkspaceHeadMismatch)),
        ),
        (
            Observed::Known(Workspace::Clean(sha('b'))),
            Action::Ask(Question::Repair(Repair::WorkspaceHeadMismatch)),
        ),
        (
            Observed::Known(Workspace::Absent),
            Action::Wait(WaitReason::WorkspaceUnknown),
        ),
    ] {
        assert_eq!(
            decide(
                &task,
                &Observation {
                    workspace,
                    ..open.clone()
                }
            ),
            action
        );
    }
    let closed = Observation {
        forge: Observed::Known(Forge::Closed(pr('a'))),
        ..open.clone()
    };
    assert_eq!(
        task.reconcile(&closed),
        Action::Ask(Question::Repair(Repair::PullRequestUnavailable))
    );
    assert_eq!(task.reconcile(&closed), Action::Wait(WaitReason::Question));
    assert_eq!(
        task.reconcile(&observation()),
        Action::Wait(WaitReason::Question)
    );
    assert_eq!(task.reconcile(&open), Action::Advance(Phase::Reviewing));
    assert_eq!(task.question(), None);
    let bearer = start(&mut task, &open, Role::Reviewer, "reviewer", "review-1");
    let report = Report::Review {
        head: sha('b'),
        decision: Review::Approve,
        summary: "Wrong head".into(),
        finding_titles: Vec::new(),
        no_code_defect: false,
    };
    assert_eq!(
        task.record_report(&instance(&task), &[0; 32], report.clone()),
        Err(CommandError::InvalidReportCredential)
    );
    assert_eq!(
        task.record_report(&instance(&task), bearer.as_bytes(), report),
        Err(CommandError::ReportDoesNotMatch)
    );
    let prepare = host(&task, open.clone(), RunState::ReadyToSend);
    assert_eq!(
        decide(&task, &prepare),
        Action::Launch {
            role: Role::Reviewer,
            via: Launch::SendPrepared
        }
    );
    let unavailable = Observation {
        forge: Observed::Unknown,
        ..prepare
    };
    assert_eq!(
        decide(&task, &unavailable),
        Action::Wait(WaitReason::ForgeUnknown)
    );
}

#[test]
fn restoring_a_review_entry_rejects_planner_acceptance() {
    let (mut task, _) = working();
    let forge = merged('a', Workspace::Dirty);
    task.reconcile(&forge);
    task.command(
        Command::Answer(Answer::Accept {
            head: sha('a'),
            reason: "checked the work".into(),
        }),
        &planner(),
        &forge,
    )
    .expect("brief entry permits planner acceptance");
    let mut saved = serde_json::to_value(&task).expect("encode routine state");
    assert_eq!(
        serde_json::from_value::<Task>(saved.clone()).expect("restore routine state"),
        task
    );
    saved["identity"]["entry"] = serde_json::json!("review_entry");
    assert!(serde_json::from_value::<Task>(saved).is_err());
}

#[test]
fn a_forge_outage_does_not_charge_a_failure_and_new_heads_retire_retry_questions() {
    let mut task = task(Entry::ReviewEntry);
    let old_head = open('a', CheckState::Ready);
    let idle = retained(old_head.clone(), "reviewer", RetainedThread::Queueable);
    start(
        &mut task,
        &old_head,
        Role::Reviewer,
        "reviewer",
        "first review",
    );
    for _ in 0..2 {
        task.record_send(&instance(&task), 2).unwrap();
        let ended = host(&task, old_head.clone(), RunState::Gone);
        assert_eq!(task.reconcile(&ended), Action::Relaunch(Role::Reviewer));
        start(&mut task, &idle, Role::Reviewer, "reviewer", "retry review");
    }

    let outage = host(&task, observation(), RunState::Gone);
    assert_eq!(
        task.reconcile(&outage),
        Action::Wait(WaitReason::ForgeUnknown)
    );
    assert_eq!(task.attempts(), 2);
    assert_eq!(task.question(), None);

    let new_head = open('b', CheckState::Ready);
    let mut recovered = task.clone();
    let ended_at_new_head = host(&recovered, new_head.clone(), RunState::Ended);
    assert_eq!(
        recovered.reconcile(&ended_at_new_head),
        Action::Advance(Phase::Reviewing)
    );
    assert_eq!(recovered.attempts(), 0);
    assert_eq!(recovered.question(), None);

    let ended_at_old_head = host(&task, old_head, RunState::Gone);
    assert_eq!(
        task.reconcile(&ended_at_old_head),
        Action::Ask(Question::Retry {
            role: Role::Reviewer
        })
    );
    assert_eq!(task.attempts(), 3);
    assert_eq!(
        task.command(Command::Answer(Answer::Retry), &planner(), &outage),
        Err(CommandError::HeadUnverified)
    );
    assert_eq!(task.attempts(), 3);
    assert_eq!(
        task.command(Command::Answer(Answer::Retry), &planner(), &new_head),
        Err(CommandError::AnswerDoesNotMatch)
    );
    assert_eq!(task.reconcile(&new_head), Action::Advance(Phase::Reviewing));
    assert_eq!(task.attempts(), 0);
    assert_eq!(task.question(), None);
}

fn remind(task: &mut Task, observation: &Observation, thread: &str) -> CallbackCredential {
    let credential = task
        .reserve_report_reminder(
            observation,
            LaunchInputs {
                thread: thread.into(),
                started_at: 3,
                input: "report reminder".into(),
                scratch: None,
            },
            &SEED,
        )
        .expect("reserve reminder");
    task.record_send(&instance(task), 4).unwrap();
    credential
}

#[test]
fn a_silent_report_only_reminder_parks_with_an_owner_action() {
    let base = task(Entry::Brief);
    let mut task = Task::new_report_only(
        base.identity().clone(),
        base.brief().text.clone(),
        "fixture".into(),
        Some(("delivery".into(), sha('a'))),
    );
    let obs = observation();
    assert_eq!(task.reconcile(&obs), Action::Advance(Phase::Working));
    let obs = Observation {
        workspace: Observed::Known(Workspace::Clean(sha('a'))),
        ..obs
    };
    start(&mut task, &obs, Role::Worker, "worker", "write report");
    let ended = host(&task, obs.clone(), RunState::Ended);
    remind(&mut task, &ended, "worker");
    let ended = host(&task, obs, RunState::Ended);
    assert_eq!(task.reconcile(&ended), Action::Advance(Phase::Blocked));
    assert!(task.run().is_none());
    let failure = task.report_task().unwrap().failure.as_deref().unwrap();
    assert!(failure.contains("report reminder ended without an authenticated report"));
    assert!(failure.contains("Move to work"));
    assert_eq!(decide(&task, &ended), Action::Nothing);
}

#[test]
fn an_exact_silent_review_gets_one_reminder_or_an_owner_question() {
    let mut task = task(Entry::ReviewEntry);
    let open = open('a', CheckState::Ready);
    let original_credential = start(&mut task, &open, Role::Reviewer, "reviewer", "review");
    let original = instance(&task);
    let not_ended = host(&task, open.clone(), RunState::IdleWithoutTerminalRun);
    assert_eq!(
        decide(&task, &not_ended),
        Action::Wait(WaitReason::IdleWithoutTerminalRun)
    );
    let ended = host(&task, open.clone(), RunState::Ended);
    assert_eq!(decide(&task, &ended), Action::RemindReport);
    let credential = remind(&mut task, &ended, "reviewer");
    let reminder = instance(&task);
    let mut task: Task = serde_json::from_str(&serde_json::to_string(&task).unwrap()).unwrap();
    let run = task.run().unwrap();
    assert_eq!(run.report_reminder_for(), Some(original.as_str()));
    assert_eq!(run.launch().thread, "reviewer");
    assert_eq!(run.launch().review_head, Some(sha('a')));
    assert_eq!(task.attempts(), 0);
    assert_eq!(decide(&task, &ended), Action::Wait(WaitReason::HostUnknown));
    let ended = host(&task, open.clone(), RunState::Ended);
    let mut silent = task.clone();
    assert!(
        matches!(silent.reconcile(&ended), Action::Ask(Question::Work { prompt, .. })
        if prompt.contains("report reminder ended without an authenticated report")
            && prompt.contains("Inspect the retained thread"))
    );
    assert!(silent.run().is_none());
    assert_eq!(silent.reconcile(&ended), Action::Wait(WaitReason::Question));

    let approval = |head| Report::Review {
        head,
        decision: Review::Approve,
        summary: "Actual earlier review".into(),
        finding_titles: Vec::new(),
        no_code_defect: false,
    };
    assert_eq!(
        task.record_report(
            &original,
            original_credential.as_bytes(),
            approval(sha('a'))
        ),
        Err(CommandError::InvalidReportCredential)
    );
    assert_eq!(
        task.record_report(&reminder, credential.as_bytes(), approval(sha('b'))),
        Err(CommandError::ReportDoesNotMatch)
    );
    let external = host(
        &task,
        merged('a', Workspace::Clean(sha('a'))),
        RunState::Ended,
    );
    assert!(matches!(
        decide(&task, &external),
        Action::Ask(Question::Accept { .. })
    ));
    report(&mut task, &credential, approval(sha('a')));
    report(&mut task, &credential, approval(sha('a')));
    assert_eq!(task.reconcile(&ended), Action::Advance(Phase::Merging));
}

#[test]
fn a_prepared_review_rechecks_the_pr_and_worktree_without_charging_a_failure() {
    let mut task = task(Entry::ReviewEntry);
    let current = open('a', CheckState::Ready);
    start(
        &mut task,
        &current,
        Role::Reviewer,
        "reviewer",
        "prepared review",
    );
    let unknown_workspace = Observation {
        workspace: Observed::Unknown,
        ..current.clone()
    };
    let unknown = host(&task, unknown_workspace, RunState::ReadyToSend);
    assert_eq!(
        task.reconcile(&unknown),
        Action::Wait(WaitReason::WorkspaceUnknown)
    );
    assert!(task.run().is_some());

    let wrong_head = Observation {
        workspace: Observed::Known(Workspace::Clean(sha('b'))),
        ..current.clone()
    };
    let dirty = Observation {
        workspace: Observed::Known(Workspace::Dirty),
        ..current.clone()
    };
    let closed = Observation {
        forge: Observed::Known(Forge::Closed(pr('a'))),
        ..current
    };
    for invalid in [wrong_head, dirty, closed, open('b', CheckState::Ready)] {
        let mut task = task.clone();
        let ready = host(&task, invalid, RunState::ReadyToSend);
        assert_eq!(task.reconcile(&ready), Action::Advance(Phase::Reviewing));
        assert!(task.run().is_none());
        assert_eq!(task.attempts(), 0);
        assert_eq!(task.question(), None);
    }
}

#[test]
fn a_superseded_review_with_possible_delivery_is_revoked_until_quiescent() {
    let mut task = task(Entry::ReviewEntry);
    let current = open('a', CheckState::Ready);
    let bearer = start(&mut task, &current, Role::Reviewer, "reviewer", "review");
    let instance = task.run().expect("run").launch().instance.clone();
    task.record_send(&instance, 1)
        .expect("record possible send");
    let changed = open('b', CheckState::Ready);
    let ready = host(&task, changed.clone(), RunState::ReadyToSend);
    assert_eq!(task.reconcile(&ready), Action::Revoke);
    assert!(task.run().expect("stop must settle first").revoked());
    assert_eq!(task.attempts(), 0);
    let approval = Report::Review {
        head: sha('a'),
        decision: Review::Approve,
        summary: "old review".into(),
        finding_titles: Vec::new(),
        no_code_defect: false,
    };
    assert_eq!(
        task.record_report(&instance, bearer.as_bytes(), approval),
        Err(CommandError::InvalidReportCredential)
    );
    let ended = host(&task, changed, RunState::Ended);
    assert_eq!(task.reconcile(&ended), Action::Advance(Phase::Reviewing));
    assert!(task.run().is_none());
}

#[test]
fn a_reservation_after_move_cannot_restore_the_old_bearer() {
    let (mut task, obs) = working();
    let original = start(&mut task, &obs, Role::Worker, "worker", "same wire inputs");
    let prepared = task.run().expect("bound").launch().clone();
    let ready = host(&task, obs.clone(), RunState::ReadyToSend);
    assert_eq!(
        task.reconcile(&ready),
        Action::Launch {
            role: Role::Worker,
            via: Launch::SendPrepared
        }
    );
    assert_eq!(task.run().expect("still bound").launch(), &prepared);
    task.command(Command::Move(Phase::Working), &planner(), &obs)
        .expect("move");
    let ended = host(&task, obs.clone(), RunState::Ended);
    task.reconcile(&ended);
    let saved = serde_json::to_string(&task).expect("encode");
    let mut task: Task = serde_json::from_str(&saved).expect("restore counter");

    let idle = retained(obs, "worker", RetainedThread::Queueable);
    let fresh = start(&mut task, &idle, Role::Worker, "worker", "same wire inputs");
    let current = instance(&task);
    assert_eq!(task.run().expect("bound").launch().label, prepared.label);
    assert_ne!(current, prepared.instance);
    assert_ne!(fresh.as_bytes(), original.as_bytes());
    for supplied in [&prepared.instance, &current] {
        assert_eq!(
            task.record_report(supplied, original.as_bytes(), Report::Work(pr('a').into())),
            Err(CommandError::InvalidReportCredential)
        );
    }
    report(&mut task, &fresh, Report::Work(pr('a').into()));
}

#[test]
fn a_settled_reviewer_report_survives_forge_outage_and_applies_to_a_fresh_merge() {
    let mut task = task(Entry::ReviewEntry);
    let bearer = start(
        &mut task,
        &open('a', CheckState::Ready),
        Role::Reviewer,
        "reviewer",
        "review",
    );
    report(
        &mut task,
        &bearer,
        Report::Review {
            head: sha('a'),
            decision: Review::Approve,
            summary: "Reviewed".into(),
            finding_titles: Vec::new(),
            no_code_defect: false,
        },
    );
    let timeout = host(&task, observation(), RunState::Ended);
    assert_eq!(
        task.reconcile(&timeout),
        Action::Wait(WaitReason::ForgeUnknown)
    );
    assert_eq!(task.attempts(), 0);
    assert!(task.run().expect("waiting for forge").report().is_some());

    let merged = host(&task, merged('a', Workspace::Absent), RunState::Ended);
    assert_eq!(task.reconcile(&merged), Action::Advance(Phase::Closing));
    assert!(
        matches!(task.verdict(), Some(Verdict::Reviewed { head, decision: Review::Approve, .. }) if *head == sha('a'))
    );
    assert!(task.finish_close(&merged));
}

#[test]
fn confirmed_merge_recovery_continues_the_worker_and_requires_a_published_revision() {
    for (checks, expected) in [
        (CheckState::Conflict, "resolve the conflicts"),
        (CheckState::BaseMoved, "The base moved"),
        (
            CheckState::FailedRequired(vec!["Test / Linux".into()]),
            "Test / Linux",
        ),
    ] {
        let mut task = ready_for_merge();
        let stale = open('b', checks.clone());
        assert_eq!(decide(&task, &stale), Action::Advance(Phase::Reviewing));
        let blocked = open('a', checks);
        assert_eq!(task.reconcile(&blocked), Action::Advance(Phase::Working));
        let instruction = task
            .work_instruction()
            .expect("retained worker instruction");
        assert!(instruction.contains(expected), "{instruction}");
        assert!(instruction.contains(sha('a').as_str()));
        assert!(task.question().is_none());
        assert!(task.verdict().is_none());

        let idle = retained(blocked.clone(), "worker", RetainedThread::Queueable);
        let credential = start(
            &mut task,
            &idle,
            Role::Worker,
            "worker",
            "frozen continuation",
        );
        for code_changed in [None, Some(false), Some(true)] {
            let mut same = task.clone();
            let work = declared_work('a', code_changed);
            // A check rerun can answer at this head, so intake wants the declaration.
            if same.awaits_check_rerun() && code_changed != Some(false) {
                assert_eq!(
                    same.record_report(&instance(&same), credential.as_bytes(), work),
                    Err(CommandError::RevisionHeadUnchanged)
                );
                continue;
            }
            report(&mut same, &credential, work);
            let ended = host(&same, blocked.clone(), RunState::Ended);
            assert_eq!(
                same.reconcile(&ended),
                Action::Ask(Question::Repair(Repair::RevisionHasSameHead)),
                "{code_changed:?}"
            );
            assert_eq!(decide(&same, &blocked), Action::Wait(WaitReason::Question));
        }

        let fresh = open('b', CheckState::Ready);
        report(&mut task, &credential, Report::Work(pr('b').into()));
        let ended = host(&task, fresh.clone(), RunState::Ended);
        assert_eq!(task.reconcile(&ended), Action::Advance(Phase::Reviewing));
        assert!(task.work_instruction().is_none());
        assert_eq!(
            task.command(Command::Move(Phase::Merging), &planner(), &fresh),
            Err(CommandError::MergeAuthorityRequired)
        );
    }
}

#[test]
fn only_a_check_failure_return_takes_the_unchanged_head_back_to_review() {
    let failed = || CheckState::FailedRequired(vec!["Test / Linux".into()]);
    let same_head = Action::Ask(Question::Repair(Repair::RevisionHasSameHead));
    let review = Action::Advance(Phase::Reviewing);
    for (returned, current, expected) in [
        (failed(), CheckState::Pending, review.clone()),
        (failed(), CheckState::Ready, review),
        (
            failed(),
            CheckState::Unknown,
            Action::Wait(WaitReason::ForgeUnknown),
        ),
        (failed(), failed(), same_head.clone()),
        (failed(), CheckState::Conflict, same_head.clone()),
        (CheckState::Conflict, CheckState::Ready, same_head.clone()),
        (
            CheckState::BaseMoved,
            CheckState::Pending,
            same_head.clone(),
        ),
    ] {
        let mut task = ready_for_merge();
        let blocked = open('a', returned.clone());
        assert_eq!(task.reconcile(&blocked), Action::Advance(Phase::Working));
        assert_eq!(task.awaits_check_rerun(), returned == failed());
        // The continuation survives storage between the return and the report.
        let mut task: Task = serde_json::from_value(serde_json::to_value(&task).unwrap()).unwrap();
        let idle = retained(blocked, "worker", RetainedThread::Queueable);
        let bearer = start(&mut task, &idle, Role::Worker, "worker", "rerun");
        if returned == failed() {
            for code_changed in [None, Some(true)] {
                let work = declared_work('a', code_changed);
                assert_eq!(
                    task.record_report(&instance(&task), bearer.as_bytes(), work),
                    Err(CommandError::RevisionHeadUnchanged),
                    "{code_changed:?}"
                );
            }
        }
        report(&mut task, &bearer, declared_work('a', Some(false)));
        let observed = open('a', current.clone());
        if returned == failed() {
            for code_changed in [None, Some(true)] {
                let mut old = stored_with_declaration(&task, code_changed);
                let ended = host(&old, observed.clone(), RunState::Ended);
                // An unread merge gate still waits before any decision.
                let owed = if current == CheckState::Unknown {
                    Action::Wait(WaitReason::ForgeUnknown)
                } else {
                    same_head.clone()
                };
                assert_eq!(old.reconcile(&ended), owed, "{code_changed:?} {current:?}");
            }
        }
        let ended = host(&task, observed, RunState::Ended);
        assert_eq!(task.reconcile(&ended), expected, "{returned:?} {current:?}");
        if task.phase() == Phase::Reviewing {
            assert!(task.verdict().is_none());
            assert!(task.same_head_revision_summary().is_some());
            assert_eq!(
                task.command(
                    Command::Move(Phase::Merging),
                    &planner(),
                    &open('a', current)
                ),
                Err(CommandError::MergeAuthorityRequired)
            );
        }
    }
}

/// A reviewed head with changes requested, and its resumed worker.
fn revising(no_code_defect: bool) -> (Task, CallbackCredential, Observation) {
    let (mut task, obs) = working();
    let bearer = start(&mut task, &obs, Role::Worker, "worker", "work-1");
    report(&mut task, &bearer, Report::Work(pr('a').into()));
    let review = open('a', CheckState::Pending);
    assert_eq!(task.reconcile(&review), Action::Advance(Phase::Reviewing));
    let bearer = start(&mut task, &review, Role::Reviewer, "reviewer", "review-1");
    let mut wire = serde_json::json!({"review": {
        "head": sha('a'), "decision": "changes",
        "summary": "Correct the PR description", "finding_titles": ["Description"],
    }});
    if no_code_defect {
        wire["review"]["no_code_defect"] = true.into();
    }
    report(&mut task, &bearer, serde_json::from_value(wire).unwrap());
    assert_eq!(task.reconcile(&review), Action::Advance(Phase::Working));
    // A verdict stored without the field still requires a new head.
    let stored = serde_json::to_value(task.verdict()).unwrap();
    assert_eq!(
        stored["reviewed"].get("no_code_defect").is_some(),
        no_code_defect
    );
    let worker = retained(review.clone(), "worker", RetainedThread::Queueable);
    let bearer = start(&mut task, &worker, Role::Worker, "worker", "work-2");
    (restored(&task), bearer, review)
}

fn assert_exact_head_review_before_merge(task: &mut Task, review: &Observation) {
    assert_eq!(task.phase(), Phase::Reviewing);
    assert!(task.same_head_revision_summary().is_some());
    assert_eq!(
        task.command(Command::Move(Phase::Merging), &planner(), review),
        Err(CommandError::MergeAuthorityRequired)
    );
    assert_eq!(
        decide(
            task,
            &retained(review.clone(), "reviewer", RetainedThread::Queueable)
        ),
        Action::Launch {
            role: Role::Reviewer,
            via: Launch::Continue {
                thread: "reviewer".into()
            }
        }
    );
}

#[test]
fn only_declared_false_answers_a_change_request_at_the_same_head() {
    for no_code_defect in [false, true] {
        for code_changed in [None, Some(true)] {
            let (mut task, bearer, _) = revising(no_code_defect);
            let instance = instance(&task);
            assert_eq!(
                task.record_report(
                    &instance,
                    bearer.as_bytes(),
                    declared_work('a', code_changed)
                ),
                Err(CommandError::RevisionHeadUnchanged),
                "{no_code_defect} {code_changed:?}"
            );
            assert!(task.run().unwrap().report().is_none());
            // A changed head needs no particular declaration.
            report(&mut task, &bearer, declared_work('b', code_changed));
            let fresh = open('b', CheckState::Pending);
            let ended = host(&task, fresh, RunState::Ended);
            assert_eq!(task.reconcile(&ended), Action::Advance(Phase::Reviewing));
        }

        let (mut task, bearer, review) = revising(no_code_defect);
        let instance = instance(&task);
        report(&mut task, &bearer, declared_work('a', Some(false)));
        let stored = serde_json::to_value(&task).unwrap();
        assert_eq!(stored["run"]["report"]["work"]["code_changed"], false);
        let mut task = restored(&task);
        assert_eq!(
            task.record_report(
                &instance,
                bearer.as_bytes(),
                declared_work('a', Some(false))
            ),
            Ok(())
        );
        for changed in [None, Some(true)] {
            assert_eq!(
                task.record_report(&instance, bearer.as_bytes(), declared_work('a', changed)),
                Err(CommandError::ReportAlreadyReceived),
                "{changed:?}"
            );
        }
        // The declaration doesn't stand in for the forge's view of the PR.
        for (forge, expected) in [
            (observation(), Action::Wait(WaitReason::ForgeUnknown)),
            (
                open('b', CheckState::Ready),
                Action::Ask(Question::Repair(Repair::PullRequestUnavailable)),
            ),
        ] {
            let observed = host(&task, forge, RunState::Ended);
            assert_eq!(decide(&task, &observed), expected);
        }
        let ended = host(&task, review.clone(), RunState::Ended);
        assert_eq!(task.reconcile(&ended), Action::Advance(Phase::Reviewing));
        assert_exact_head_review_before_merge(&mut task, &review);
    }
}

#[test]
fn a_stored_same_head_report_without_declared_false_still_owes_a_new_head() {
    // Older engines stored no field for omitted or false, and `true` as itself.
    for no_code_defect in [false, true] {
        for code_changed in [None, Some(true)] {
            let (mut task, bearer, review) = revising(no_code_defect);
            let instance = instance(&task);
            report(&mut task, &bearer, declared_work('a', Some(false)));
            let mut task = stored_with_declaration(&task, code_changed);
            // Its identical retry stays harmless; a later declaration can't replace it.
            assert_eq!(
                task.record_report(
                    &instance,
                    bearer.as_bytes(),
                    declared_work('a', code_changed)
                ),
                Ok(())
            );
            assert_eq!(
                task.record_report(
                    &instance,
                    bearer.as_bytes(),
                    declared_work('a', Some(false))
                ),
                Err(CommandError::ReportAlreadyReceived)
            );
            let ended = host(&task, review.clone(), RunState::Ended);
            assert_eq!(
                task.reconcile(&ended),
                Action::Ask(Question::Repair(Repair::RevisionHasSameHead)),
                "{no_code_defect} {code_changed:?}"
            );
            assert_eq!(task.phase(), Phase::Working);
            assert_eq!(
                task.command(Command::Move(Phase::Merging), &planner(), &review),
                Err(CommandError::MergeAuthorityRequired)
            );
        }
    }
}

#[test]
fn a_legacy_merge_blocked_answer_uses_the_code_owner_continuation() {
    let mut task = ready_for_merge();
    let blocked = open('a', CheckState::Blocked);
    assert_eq!(
        task.reconcile(&blocked),
        Action::Ask(Question::Repair(Repair::MergeBlocked))
    );
    let instruction = "Rebase and report the published head";
    assert_eq!(
        task.command(
            Command::Answer(Answer::Work(instruction.into())),
            &planner(),
            &open('b', CheckState::Ready),
        ),
        Err(CommandError::AnswerDoesNotMatch)
    );
    task.command(
        Command::Answer(Answer::Work(instruction.into())),
        &planner(),
        &blocked,
    )
    .expect("apply existing question's work answer");
    assert_eq!(task.phase(), Phase::Working);
    assert_eq!(task.work_instruction(), Some(instruction));
    assert!(task.question().is_none());
    let idle = retained(blocked, "worker", RetainedThread::Queueable);
    assert_eq!(
        decide(&task, &idle),
        Action::Launch {
            role: Role::Worker,
            via: Launch::Continue {
                thread: "worker".into()
            }
        }
    );
}

#[test]
fn amend_rejects_a_changed_queue_priority_while_allowing_unrelated_amendments() {
    let obs = observation();
    let mut normal = task(Entry::Brief);
    for priority in ["promoted", "normal"] {
        assert_eq!(
            normal.command(
                Command::Amend(format!(
                    "---\nqueue:\n  complexity: low\n  priority: {priority}\n---\n# Body"
                )),
                &planner(),
                &obs,
            ),
            Err(CommandError::QueuePriorityChanged)
        );
    }
    assert_eq!(normal.brief().version, 1);
    assert_eq!(normal.queue_priority(), QueuePriority::Normal);

    // Command-driven promotion survives a prose amendment that omits queue.priority.
    normal.set_queue_priority(QueuePriority::Promoted);
    normal
        .command(Command::Amend("Updated greeting".into()), &planner(), &obs)
        .expect("prose-only amend keeps command priority");
    assert_eq!(normal.brief().version, 2);
    assert_eq!(normal.queue_priority(), QueuePriority::Promoted);

    let mut promoted = Task::new(
        normal.identity().clone(),
        "---\nqueue:\n  complexity: low\n  priority: promoted\n---\n# Promoted".into(),
        None,
    );
    assert_eq!(promoted.queue_priority(), QueuePriority::Promoted);
    assert_eq!(
        promoted.command(
            Command::Amend("---\nqueue:\n  complexity: low\n---\n# Dropped".into()),
            &planner(),
            &obs,
        ),
        Err(CommandError::QueuePriorityChanged)
    );
    assert_eq!(
        promoted.command(
            Command::Amend(
                "---\nqueue:\n  complexity: low\n  priority: normal\n---\n# Demoted".into()
            ),
            &planner(),
            &obs,
        ),
        Err(CommandError::QueuePriorityChanged)
    );
    promoted
        .command(
            Command::Amend(
                "---\nqueue:\n  complexity: low\n  priority: promoted\n---\n# Clarified".into(),
            ),
            &planner(),
            &obs,
        )
        .expect("keeping queue.priority allows amend");
    assert_eq!(promoted.brief().version, 2);
    assert_eq!(promoted.queue_priority(), QueuePriority::Promoted);
}

#[test]
fn amend_rejects_a_changed_baseline_lane_on_a_report_only_task() {
    let obs = observation();
    let head = sha('1');
    let mut report = Task::new_report_only(
        task(Entry::Brief).identity().clone(),
        "---\nqueue:\n  complexity: low\n  reportLane: qa-r2\n  baselineLane: qa-r1\n---\n# Assess"
            .into(),
        "fixture".into(),
        Some(("qa-r2".into(), head)),
    );
    report.set_report_baselines(vec![ReportArtifact {
        key: "qa-r1".into(),
        version: 2,
        digest: "b".repeat(64),
    }]);

    assert_eq!(
        report.command(
            Command::Amend(
                "---\nqueue:\n  complexity: low\n  reportLane: qa-r2\n  baselineLane: qa-other\n---\n# Assess"
                    .into(),
            ),
            &planner(),
            &obs,
        ),
        Err(CommandError::ReportPolicyChanged)
    );
    assert_eq!(
        report.command(
            Command::Amend(
                "---\nqueue:\n  complexity: low\n  reportLane: qa-r2\n---\n# Assess".into(),
            ),
            &planner(),
            &obs,
        ),
        Err(CommandError::ReportPolicyChanged)
    );
    report
        .command(
            Command::Amend(
                "---\nqueue:\n  complexity: low\n  reportLane: qa-r2\n  baselineLane: [qa-r1]\n---\n# Clarified"
                    .into(),
            ),
            &planner(),
            &obs,
        )
        .expect("keeping the same baselineLane allows prose amend");
    assert_eq!(report.brief().version, 2);
}

#[test]
fn batch_mutators_refuse_invalid_states_without_mutating() {
    // 1. begin_wave_review refuses when not in Working or when a run is bound.
    let mut queued = restored(&task(Entry::Brief));
    assert!(!queued.begin_wave_review(sha('a')));
    assert_eq!(queued.phase(), Phase::Queued);
    assert!(queued.wave_review_head().is_none());

    let (mut busy, obs) = working();
    start(&mut busy, &obs, Role::Worker, "worker-1", "work");
    let mut busy = restored(&busy);
    assert!(!busy.begin_wave_review(sha('a')));
    assert_eq!(busy.phase(), Phase::Working);
    assert!(busy.wave_review_head().is_none());

    // 2. ask_batch_exceptions refuses when a run is bound or a question is already open.
    assert!(
        busy.ask_batch_exceptions(sha('a'), "Needs guidance".into())
            .is_none()
    );
    assert!(busy.question().is_none());

    let (idle, _) = working();
    let mut idle = restored(&idle);
    let asked = idle
        .ask_batch_exceptions(sha('b'), "First exception".into())
        .expect("idle task without question accepts batch exceptions");
    assert_eq!(
        asked,
        Question::BatchExceptions {
            head: sha('b'),
            prompt: "First exception".into(),
        }
    );
    assert!(
        idle.ask_batch_exceptions(sha('c'), "Duplicate exception".into())
            .is_none()
    );
    assert_eq!(idle.question(), Some(&asked));

    // 3. set_batch_phase refuses when a run is bound or a PR is attached.
    assert!(!busy.set_batch_phase(Phase::Done));
    assert_eq!(busy.phase(), Phase::Working);

    let mut with_pr = restored(&task(Entry::ReviewEntry));
    assert!(!with_pr.set_batch_phase(Phase::Done));
    assert_eq!(with_pr.phase(), Phase::Reviewing);

    // Valid idle transitions succeed and round-trip cleanly.
    let (mut ready, _) = working();
    assert!(ready.begin_wave_review(sha('d')));
    let ready = restored(&ready);
    assert_eq!(ready.phase(), Phase::Reviewing);
    assert_eq!(ready.wave_review_head(), Some(&sha('d')));

    let (mut empty, _) = working();
    assert!(empty.set_batch_phase(Phase::Closing));
    let empty = restored(&empty);
    assert_eq!(empty.phase(), Phase::Closing);
}

#[test]
fn stalled_preparing_runs_bound_retries_and_ask_planner() {
    let (mut task, _) = working();
    let clean = Observation {
        host: Observed::Unknown,
        forge: Observed::Known(Forge::Absent),
        workspace: Observed::Known(Workspace::Clean(sha('a'))),
    };

    for expected_attempts in 1..=2 {
        let base = if task.threads().get(Role::Worker).is_some() {
            retained(clean.clone(), "worker", RetainedThread::Queueable)
        } else {
            clean.clone()
        };
        start(&mut task, &base, Role::Worker, "worker", "frozen");
        task.revoke_stalled_run();
        assert!(task.run().unwrap().preparing_stalled());
        let ended = host(&task, clean.clone(), RunState::Ended);
        assert_eq!(task.reconcile(&ended), Action::Relaunch(Role::Worker));
        assert_eq!(task.attempts(), expected_attempts);
        assert!(task.question().is_none());
    }

    let base = retained(clean.clone(), "worker", RetainedThread::Queueable);
    start(&mut task, &base, Role::Worker, "worker", "frozen");
    task.revoke_stalled_run();
    let ended = host(&task, clean, RunState::Ended);
    assert_eq!(
        task.reconcile(&ended),
        Action::Ask(Question::Retry { role: Role::Worker })
    );
    assert_eq!(task.attempts(), 3);
    assert_eq!(
        task.question(),
        Some(&Question::Retry { role: Role::Worker })
    );
}

#[test]
fn pre_start_cancelled_checks_request_rerun_without_waking_worker() {
    let mut task = ready_for_merge();
    let runs = vec![WorkflowRunRef {
        run_id: 42_000_000_001,
        run_attempt: 1,
    }];
    let payload = Box::new(PreStartCancelled {
        runner_shortage: None,
        checks: vec!["macOS (arm64)".into()],
        workflow_runs: runs,
    });
    let cancelled = open('a', CheckState::PreStartCancelled(payload.clone()));
    assert_eq!(
        decide(&task, &cancelled),
        Action::RerunChecks {
            head: sha('a'),
            cancelled: payload.clone(),
        }
    );
    assert_eq!(task.phase(), Phase::Merging);

    // An unapproved head still returns to Reviewing even if its checks cancelled pre-start.
    let unapproved = open('b', CheckState::PreStartCancelled(payload));
    assert_eq!(
        decide(&task, &unapproved),
        Action::Advance(Phase::Reviewing)
    );

    // Without a workflow run ID, pre-start cancelled checks fall back to waking the worker.
    let without_runs = open(
        'a',
        CheckState::PreStartCancelled(Box::new(PreStartCancelled {
            runner_shortage: None,
            checks: vec!["macOS (arm64)".into()],
            workflow_runs: Vec::new(),
        })),
    );
    assert_eq!(
        task.reconcile(&without_runs),
        Action::Advance(Phase::Working)
    );
    assert!(task.awaits_check_rerun());
}

#[test]
fn a_third_startup_stall_blocks_a_report_only_task() {
    let base = task(Entry::Brief);
    let mut task = Task::new_report_only(
        base.identity().clone(),
        base.brief().text.clone(),
        "fixture".into(),
        None,
    );
    assert_eq!(
        task.reconcile(&observation()),
        Action::Advance(Phase::Working)
    );
    let clean = Observation {
        workspace: Observed::Known(Workspace::Clean(sha('a'))),
        ..observation()
    };

    for stall in 1..=3 {
        let launch = if task.threads().get(Role::Worker).is_some() {
            retained(clean.clone(), "worker", RetainedThread::Queueable)
        } else {
            clean.clone()
        };
        start(&mut task, &launch, Role::Worker, "worker", "write report");
        task.record_send(&instance(&task), stall).unwrap();
        task.revoke_stalled_run();

        // The send stays uncertain until the host proves the run quiescent.
        let running = host(&task, clean.clone(), RunState::Running);
        for uncertain in [&clean, &running] {
            assert_eq!(
                task.reconcile(uncertain),
                Action::Wait(WaitReason::Stopping)
            );
            assert!(task.run().expect("still bound").revoked());
        }

        let ended = host(&task, clean.clone(), RunState::Ended);
        let expected = if stall < 3 {
            Action::Relaunch(Role::Worker)
        } else {
            Action::Advance(Phase::Blocked)
        };
        assert_eq!(task.reconcile(&ended), expected);
        assert!(task.run().is_none());
        assert_eq!(u64::from(task.attempts()), stall);
    }

    assert_eq!(task.phase(), Phase::Blocked);
    assert_eq!(task.question(), None);
    assert!(task.report_task().unwrap().failure.is_some());
    assert_eq!(decide(&task, &clean), Action::Nothing);

    task.command(
        Command::MoveWork {
            instruction: "Try the report again".into(),
        },
        &planner(),
        &clean,
    )
    .expect("owner retry");
    assert_eq!(task.phase(), Phase::Working);
    assert_eq!(task.attempts(), 0);
}

#[test]
fn held_laneless_report_records_without_finishing_until_released() {
    let base = task(Entry::Brief);
    let mut task = Task::new_report_only(
        base.identity().clone(),
        base.brief().text.clone(),
        "fixture".into(),
        None,
    );
    assert_eq!(
        task.reconcile(&observation()),
        Action::Advance(Phase::Working)
    );
    let clean = Observation {
        workspace: Observed::Known(Workspace::Clean(sha('a'))),
        ..observation()
    };
    let bearer = start(&mut task, &clean, Role::Worker, "worker", "write report");
    let run_id = instance(&task);
    task.record_send(&run_id, 1).unwrap();
    task.command(
        Command::Hold("Wait before finishing".into()),
        &operator(),
        &clean,
    )
    .expect("hold task");
    let mut task = restored(&task);

    let report: Report = serde_json::from_str(
        r#"{"report_ready":{"headline":"Audit complete","summary":"No repository changes needed."}}"#,
    )
    .expect("wire report_ready");
    task.record_report(&run_id, bearer.as_bytes(), report.clone())
        .expect("record lane-less report while held");

    assert_eq!(task.phase(), Phase::Working);
    assert!(task.hold().is_some());
    assert_eq!(task.run().and_then(Run::report), Some(&report));
    assert!(task.report_task().unwrap().delivery.is_none());

    let mut task = restored(&task);
    assert_eq!(task.reconcile(&clean), Action::Wait(WaitReason::Hold));
    assert_eq!(task.phase(), Phase::Working);

    // Identical retries stay harmless while held; conflicting reports are refused.
    task.record_report(&run_id, bearer.as_bytes(), report.clone())
        .expect("idempotent retry while held");
    let conflict: Report = serde_json::from_str(
        r#"{"report_ready":{"headline":"Different","summary":"Conflicting findings."}}"#,
    )
    .expect("conflicting wire report");
    assert_eq!(
        task.record_report(&run_id, bearer.as_bytes(), conflict),
        Err(CommandError::ReportAlreadyReceived)
    );

    task.command(Command::Release, &operator(), &clean)
        .expect("release hold");
    assert!(task.hold().is_none());
    assert_eq!(task.reconcile(&clean), Action::Advance(Phase::Done));
    assert_eq!(task.phase(), Phase::Done);
    assert!(task.run().is_none());
    let delivery = task
        .report_task()
        .unwrap()
        .delivery
        .as_ref()
        .expect("applied delivery");
    assert_eq!(delivery.headline.as_deref(), Some("Audit complete"));
    assert_eq!(delivery.summary, "No repository changes needed.");
    assert!(delivery.artifact.is_none());

    let mut task = restored(&task);
    task.record_report(&run_id, bearer.as_bytes(), report)
        .expect("idempotent retry after finish");
}

#[test]
fn operator_extend_is_refused_with_planner_reason() {
    let (mut task, obs) = working();
    assert!(task.ask_allowance(120_000, 60_000));
    let mut task = restored(&task);

    let extend: Command = serde_json::from_str(r#"{"answer":"extend"}"#).expect("wire extend");
    let error = task
        .command(extend.clone(), &operator(), &obs)
        .expect_err("operator cannot extend allowance");
    assert_eq!(error, CommandError::PlannerRequired);
    assert!(
        error.to_string().contains("planner"),
        "refusal should explain why extend cannot apply: {error}"
    );
    assert!(
        !error.to_string().contains("Use nucleus answer"),
        "refusal should not misdirect the operator to rerun extend: {error}"
    );
    assert!(matches!(task.question(), Some(Question::Allowance { .. })));

    task.command(extend, &planner(), &obs)
        .expect("planner can extend allowance");
    assert!(task.question().is_none());
}

#[test]
fn blank_work_answers_are_refused_with_a_reason() {
    let (mut task, obs) = working();
    let bearer = start(&mut task, &obs, Role::Worker, "worker", "implement");
    let run_id = instance(&task);
    task.record_report(
        &run_id,
        bearer.as_bytes(),
        Report::Question {
            prompt: "Which approach?".into(),
            options: vec!["A".into(), "B".into()],
        },
    )
    .expect("worker question");
    let ended = host(&task, obs.clone(), RunState::Ended);
    assert!(matches!(
        task.reconcile(&ended),
        Action::Ask(Question::Work { .. })
    ));
    let mut task = restored(&task);
    let version = task.brief().version;

    for wire in [
        r#"{"answer":{"work":""}}"#,
        r#"{"answer":{"work":"   "}}"#,
        r#"{"answer":{"work":"\n\t  "}}"#,
    ] {
        let command: Command = serde_json::from_str(wire).expect("wire work answer");
        let error = task
            .command(command, &planner(), &obs)
            .expect_err("blank work answer must be refused");
        assert_eq!(error, CommandError::WorkAnswerRequired);
        assert!(
            error.to_string().contains("nonblank"),
            "refusal should explain why blank work answer failed: {error}"
        );
        assert_eq!(task.brief().version, version);
        assert!(matches!(task.question(), Some(Question::Work { .. })));
    }

    let valid: Command =
        serde_json::from_str(r#"{"answer":{"work":"Use approach A"}}"#).expect("valid work answer");
    task.command(valid, &planner(), &obs)
        .expect("nonblank work answer succeeds");
    assert_eq!(task.brief().version, version + 1);
    assert!(task.brief().text.contains("Use approach A"));
    assert!(task.question().is_none());

    // Repair questions that accept `work` also refuse blank text.
    let mut repair = ready_for_merge();
    let closed = Observation {
        forge: Observed::Known(Forge::Closed(pr('a'))),
        ..obs.clone()
    };
    assert_eq!(
        repair.reconcile(&closed),
        Action::Ask(Question::Repair(Repair::PullRequestUnavailable))
    );
    let mut repair = restored(&repair);
    let blank: Command = serde_json::from_str(r#"{"answer":{"work":" \t\n"}}"#).expect("blank");
    assert_eq!(
        repair.command(blank, &planner(), &closed),
        Err(CommandError::WorkAnswerRequired)
    );
    assert_eq!(
        repair.question(),
        Some(&Question::Repair(Repair::PullRequestUnavailable))
    );
}

#[test]
fn cancel_refuses_terminal_tasks_without_mutating() {
    let cancel: Command = serde_json::from_str(r#""cancel""#).expect("wire cancel");

    let (mut done, obs) = working();
    done.command(
        Command::Done {
            reason: "Already handled".into(),
        },
        &operator(),
        &obs,
    )
    .expect("close task as done");
    let mut done = restored(&done);
    let done_before = done.clone();
    for authority in [operator(), planner()] {
        let error = done
            .command(cancel.clone(), &authority, &obs)
            .expect_err("cancel on done task must be refused");
        assert_eq!(error, CommandError::CancelTerminal);
        assert_eq!(done, done_before);
    }

    let (mut cancelled, obs) = working();
    cancelled
        .command(cancel.clone(), &operator(), &obs)
        .expect("cancel active task");
    let mut cancelled = restored(&cancelled);
    let cancelled_before = cancelled.clone();
    for authority in [operator(), planner()] {
        let error = cancelled
            .command(cancel.clone(), &authority, &obs)
            .expect_err("cancel on cancelled task must be refused");
        assert_eq!(error, CommandError::CancelTerminal);
        assert_eq!(cancelled, cancelled_before);
    }
}

#[test]
fn ci_repair_continuation_records_deterministic_base_failure_waits_and_resumes() {
    let failed = CheckState::FailedRequired(vec!["Test / Codex".into()]);
    let mut task = ready_for_merge();
    let blocked = open('a', failed);
    assert_eq!(task.reconcile(&blocked), Action::Advance(Phase::Working));
    assert!(task.allows_base_failure());
    assert!(task.awaits_check_rerun());
    assert!(task.waiting_on_base_fix().is_none());
    let instruction = task.work_instruction().expect("continuation instruction");
    assert!(instruction.contains("base_failure"), "{instruction}");
    assert!(instruction.contains("base_head"), "{instruction}");
    assert!(instruction.contains("fix_url"), "{instruction}");

    let idle = retained(blocked.clone(), "worker", RetainedThread::Queueable);
    let bearer = start(&mut task, &idle, Role::Worker, "worker", "ci repair");
    let base_report = Report::BaseFailure(nucleus_core::BaseFailureReport {
        base_head: sha('1'),
        summary: "Test / Codex fails on main due to stale constructor in #714".into(),
        fix_url: Some("https://github.com/fixture/repository/pull/723".into()),
    });
    report(&mut task, &bearer, base_report);
    let ended = host(&task, blocked.clone(), RunState::Ended);
    assert_eq!(task.reconcile(&ended), Action::Advance(Phase::Working));

    // The parked wait state survives storage and yields BaseFixPending without rerunning checks.
    let mut task = restored(&task);
    assert_eq!(task.phase(), Phase::Working);
    assert!(task.run().is_none());
    assert!(task.question().is_none());
    assert!(!task.awaits_check_rerun());
    assert!(!task.allows_base_failure());
    let wait = task
        .waiting_on_base_fix()
        .expect("task parked on base failure");
    assert_eq!(wait.base_head, sha('1'));
    assert_eq!(
        wait.fix_url.as_deref(),
        Some("https://github.com/fixture/repository/pull/723")
    );
    assert_eq!(
        decide(&task, &blocked),
        Action::Wait(WaitReason::BaseFixPending)
    );

    // Same broken base head does not resume.
    assert!(!task.resume_after_base_fix(&sha('1'), None));
    assert!(task.waiting_on_base_fix().is_some());

    // Moving to a repaired base resumes with rebase instructions and keeps base_failure allowed.
    assert!(task.resume_after_base_fix(&sha('2'), Some("effigy check")));
    assert!(task.waiting_on_base_fix().is_none());
    assert!(task.allows_base_failure());
    assert!(!task.awaits_check_rerun());
    let resumed = task.work_instruction().expect("resumed instruction");
    assert!(resumed.contains(sha('1').as_str()), "{resumed}");
    assert!(resumed.contains(sha('2').as_str()), "{resumed}");
    assert!(resumed.contains("pull/723"), "{resumed}");
    assert!(resumed.contains("effigy check"), "{resumed}");

    // If the newer base is still broken, the worker may record base_failure again.
    let mut still_broken = restored(&task);
    let idle2 = retained(blocked.clone(), "worker", RetainedThread::Queueable);
    let bearer2 = start(&mut still_broken, &idle2, Role::Worker, "worker", "retry");
    report(
        &mut still_broken,
        &bearer2,
        Report::BaseFailure(nucleus_core::BaseFailureReport {
            base_head: sha('2'),
            summary: "Unrelated commit landed; #714 failure persists".into(),
            fix_url: None,
        }),
    );
    let ended2 = host(&still_broken, blocked.clone(), RunState::Ended);
    assert_eq!(
        still_broken.reconcile(&ended2),
        Action::Advance(Phase::Working)
    );
    assert_eq!(
        still_broken
            .waiting_on_base_fix()
            .expect("second base wait")
            .base_head,
        sha('2')
    );

    // Explicit move to working clears a parked base-failure wait.
    still_broken
        .command(Command::Move(Phase::Working), &planner(), &blocked)
        .expect("move clears base failure wait");
    assert!(still_broken.waiting_on_base_fix().is_none());

    // Pushing a rebased head on the repaired base advances to fresh review.
    let bearer3 = start(&mut task, &idle2, Role::Worker, "worker", "rebase");
    let fresh = open('b', CheckState::Ready);
    report(&mut task, &bearer3, Report::Work(pr('b').into()));
    let ended3 = host(&task, fresh, RunState::Ended);
    assert_eq!(task.reconcile(&ended3), Action::Advance(Phase::Reviewing));
    assert!(task.work_instruction().is_none());
}

#[test]
fn base_failure_report_is_refused_outside_ci_repair_continuations() {
    let (mut task, obs) = working();
    let bearer = start(&mut task, &obs, Role::Worker, "worker", "initial");
    assert!(!task.allows_base_failure());
    assert_eq!(
        task.record_report(
            &instance(&task),
            bearer.as_bytes(),
            Report::BaseFailure(nucleus_core::BaseFailureReport {
                base_head: sha('1'),
                summary: "not a ci repair".into(),
                fix_url: None,
            }),
        ),
        Err(CommandError::BaseFailureNotAllowed)
    );

    // Conflict and BaseMoved continuations do not allow base_failure either.
    for checks in [CheckState::Conflict, CheckState::BaseMoved] {
        let mut task = ready_for_merge();
        let blocked = open('a', checks);
        assert_eq!(task.reconcile(&blocked), Action::Advance(Phase::Working));
        assert!(!task.allows_base_failure());
        let idle = retained(blocked, "worker", RetainedThread::Queueable);
        let bearer = start(&mut task, &idle, Role::Worker, "worker", "conflict");
        assert_eq!(
            task.record_report(
                &instance(&task),
                bearer.as_bytes(),
                Report::BaseFailure(nucleus_core::BaseFailureReport {
                    base_head: sha('1'),
                    summary: "not a check failure".into(),
                    fix_url: None,
                }),
            ),
            Err(CommandError::BaseFailureNotAllowed)
        );
    }
}

#[test]
fn a_hold_and_release_keep_a_parked_base_fix_wait() {
    let failed = CheckState::FailedRequired(vec!["Test / Codex".into()]);
    let mut task = ready_for_merge();
    let blocked = open('a', failed);
    assert_eq!(task.reconcile(&blocked), Action::Advance(Phase::Working));
    let idle = retained(blocked.clone(), "worker", RetainedThread::Queueable);
    let bearer = start(&mut task, &idle, Role::Worker, "worker", "ci repair");
    report(
        &mut task,
        &bearer,
        Report::BaseFailure(nucleus_core::BaseFailureReport {
            base_head: sha('1'),
            summary: "Test / Codex fails on main due to stale constructor in #714".into(),
            fix_url: None,
        }),
    );
    let ended = host(&task, blocked.clone(), RunState::Ended);
    assert_eq!(task.reconcile(&ended), Action::Advance(Phase::Working));
    let mut task = restored(&task);
    assert!(task.waiting_on_base_fix().is_some());

    task.command(
        Command::Hold("Hold for the base fix.".into()),
        &operator(),
        &blocked,
    )
    .expect("hold while parked");
    task.command(
        Command::ReleaseNote("Wait for the repaired base.".into()),
        &operator(),
        &blocked,
    )
    .expect("release while parked");

    // The release keeps the base-fix wait, so no worker turn starts before the repair.
    assert!(task.waiting_on_base_fix().is_some());
    assert_eq!(
        decide(&task, &blocked),
        Action::Wait(WaitReason::BaseFixPending)
    );
    assert!(!task.resume_after_base_fix(&sha('1'), None));
    assert!(task.resume_after_base_fix(&sha('2'), Some("effigy check")));

    // The one resume turn carries the base repair and the hold context.
    let resumed = task.work_instruction().expect("resumed instruction");
    assert!(resumed.contains(sha('2').as_str()), "{resumed}");
    assert!(resumed.contains("effigy check"), "{resumed}");
    assert!(resumed.contains("Hold for the base fix."), "{resumed}");
    assert!(resumed.contains("Wait for the repaired base."), "{resumed}");
    assert!(task.allows_base_failure());
}

#[test]
fn a_hold_and_release_keep_the_same_head_gate_of_a_revision() {
    let (mut task, _bearer, review) = revising(false);
    // The revision turn is live: the test below expects the run to end unreported.
    let live = instance(&task);
    task.record_send(&live, 1)
        .expect("record the revision send");
    let worker = retained(review.clone(), "worker", RetainedThread::Queueable);
    task.command(
        Command::Hold("Hold the revision.".into()),
        &operator(),
        &worker,
    )
    .expect("hold the revision");
    task.command(
        Command::ReleaseNote("Keep the description fix.".into()),
        &operator(),
        &worker,
    )
    .expect("release the revision");

    // The live run ends without a report, so the worker is reminded to report. The
    // reminder's acknowledgement starts the turn that carries the queued hold text.
    let ended = host(&task, review.clone(), RunState::Ended);
    assert_eq!(task.reconcile(&ended), Action::RemindReport);
    let reminder = remind(&mut task, &ended, "worker");
    let reminded_instance = instance(&task);
    task.record_report(
        &reminded_instance,
        reminder.as_bytes(),
        serde_json::from_value(serde_json::json!({"blocked": {"summary": "Held: acknowledged."}}))
            .unwrap(),
    )
    .expect("acknowledge the hold on the reminder");
    assert!(task.hold().is_none());
    let instruction = task.work_instruction().expect("revision instruction");
    assert!(instruction.contains("Hold the revision."), "{instruction}");
    assert!(
        instruction.contains("Keep the description fix."),
        "{instruction}"
    );

    // The same head still does not satisfy the revision gate.
    let after = host(&task, review.clone(), RunState::Ended);
    assert_eq!(task.reconcile(&after), Action::Advance(Phase::Working));
    let idle = retained(review.clone(), "worker", RetainedThread::Queueable);
    let bearer = start(&mut task, &idle, Role::Worker, "worker", "work-3");
    let instance = instance(&task);
    assert_eq!(
        task.record_report(&instance, bearer.as_bytes(), Report::Work(pr('a').into())),
        Err(CommandError::RevisionHeadUnchanged)
    );
}

#[test]
fn a_hold_and_release_keep_an_unrelated_retry_question() {
    let (mut task, obs) = working();
    start(&mut task, &obs, Role::Worker, "worker", "work-1");
    let rejected = host(&task, obs.clone(), RunState::Rejected);
    assert_eq!(task.reconcile(&rejected), Action::Relaunch(Role::Worker));
    let idle = retained(obs.clone(), "worker", RetainedThread::Queueable);
    start(&mut task, &idle, Role::Worker, "worker", "work-2");
    task.record_send(&instance(&task), 2).unwrap();
    let rejected = host(&task, obs.clone(), RunState::Rejected);
    assert_eq!(task.reconcile(&rejected), Action::Relaunch(Role::Worker));
    start(&mut task, &idle, Role::Worker, "worker", "work-3");
    let gone = host(&task, obs, RunState::Gone);
    assert_eq!(
        task.reconcile(&gone),
        Action::Ask(Question::Retry { role: Role::Worker })
    );

    task.command(
        Command::Hold("Hold while the retry waits.".into()),
        &operator(),
        &idle,
    )
    .expect("hold beside a retry question");
    task.command(Command::Release, &operator(), &idle)
        .expect("release beside a retry question");

    // Release keeps the retry question open for the planner to answer.
    assert!(matches!(
        task.question(),
        Some(Question::Retry { role: Role::Worker })
    ));
    let instruction = task.work_instruction().expect("queued hold text");
    assert!(
        instruction.contains("Hold while the retry waits."),
        "{instruction}"
    );
}

/// A worker whose bound thread has a resumed turn reserved but never sent. Its
/// acknowledged hold left the queued continuation with the first hold text.
fn resumed_worker_with_unsent_turn() -> (Task, Observation) {
    let (mut task, obs) = working();
    let bearer = start(
        &mut task,
        &obs,
        Role::Worker,
        "worker",
        "Build the greeting.",
    );
    let first = instance(&task);
    task.record_send(&first, 1).expect("record the send");
    let running = host(&task, obs.clone(), RunState::Running);
    task.command(
        Command::Hold("Hold for a check.".into()),
        &operator(),
        &running,
    )
    .expect("hold the running worker");
    task.command(Command::Release, &operator(), &running)
        .expect("release while the worker runs");
    let acknowledgement: Report =
        serde_json::from_value(serde_json::json!({"blocked": {"summary": "Held: acknowledged."}}))
            .unwrap();
    task.record_report(&first, bearer.as_bytes(), acknowledgement)
        .expect("accept the acknowledgement");
    let ended = host(&task, obs.clone(), RunState::Ended);
    assert_eq!(task.reconcile(&ended), Action::Advance(Phase::Working));
    let idle = retained(obs.clone(), "worker", RetainedThread::Queueable);
    start(&mut task, &idle, Role::Worker, "worker", "Resume.");
    (task, obs)
}

#[test]
fn a_proven_unsent_reservation_is_retired_on_release_and_the_next_turn_carries_both_texts() {
    let (mut task, obs) = resumed_worker_with_unsent_turn();
    let ready = host(&task, obs.clone(), RunState::ReadyToSend);
    task.command(
        Command::Hold("Hold for the review.".into()),
        &operator(),
        &ready,
    )
    .expect("hold before the reserved turn is sent");
    task.command(
        Command::ReleaseNote("Use the new flag.".into()),
        &operator(),
        &ready,
    )
    .expect("release with the host proving the reservation unsent");

    // The frozen reservation is retired, so the next reservation is prepared from the
    // queued continuation, which carries the hold reason and the note.
    assert!(task.run().is_none());
    assert!(task.hold().is_none());
    let instruction = task.work_instruction().expect("queued resume instruction");
    assert!(
        instruction.contains("Hold for the review."),
        "{instruction}"
    );
    assert!(instruction.contains("Use the new flag."), "{instruction}");
}

#[test]
fn an_unproven_unsent_reservation_is_revoked_and_cleared_only_once_the_host_shows_it_unsent() {
    let (mut task, obs) = resumed_worker_with_unsent_turn();
    task.command(Command::Hold("Hold.".into()), &operator(), &obs)
        .expect("hold");
    task.command(Command::ReleaseNote("Note.".into()), &operator(), &obs)
        .expect("release without host proof");

    // The frozen turn is revoked, so it cannot be sent with the stale text. The
    // host's observation of the instance settles it.
    assert!(task.run().is_some_and(nucleus_core::Run::revoked));
    assert!(task.hold().is_none());

    let ready = host(&task, obs.clone(), RunState::ReadyToSend);
    assert_eq!(task.reconcile(&ready), Action::Advance(Phase::Working));
    assert!(task.run().is_none());
    let instruction = task.work_instruction().expect("queued resume instruction");
    assert!(instruction.contains("Note."), "{instruction}");
}

#[test]
fn a_lost_acknowledgement_retry_replays_after_release_and_after_the_next_reservation() {
    let (mut task, obs) = working();
    let bearer = start(
        &mut task,
        &obs,
        Role::Worker,
        "worker",
        "Build the greeting.",
    );
    let first = instance(&task);
    task.record_send(&first, 1).expect("record the send");
    let running = host(&task, obs.clone(), RunState::Running);
    task.command(
        Command::Hold("Hold for a check.".into()),
        &operator(),
        &running,
    )
    .expect("hold the running worker");
    task.command(
        Command::ReleaseNote("Keep the old check.".into()),
        &operator(),
        &running,
    )
    .expect("release while the worker runs");

    let acknowledgement: Report =
        serde_json::from_value(serde_json::json!({"blocked": {"summary": "Held: acknowledged."}}))
            .unwrap();
    task.record_report(&first, bearer.as_bytes(), acknowledgement.clone())
        .expect("accept the acknowledgement");
    assert!(task.hold().is_none());

    // The reply is lost, so the identical retry arrives after the run was revoked.
    task.record_report(&first, bearer.as_bytes(), acknowledgement.clone())
        .expect("identical retry replays the accepted acknowledgement");

    // The revoked run settles, and the next turn reserves a new run.
    let ended = host(&task, obs.clone(), RunState::Ended);
    assert_eq!(task.reconcile(&ended), Action::Advance(Phase::Working));
    let idle = retained(obs.clone(), "worker", RetainedThread::Queueable);
    start(&mut task, &idle, Role::Worker, "worker", "Resume.");
    assert_ne!(instance(&task), first);

    // The retry still replays after the continuation is reserved, and it grants nothing.
    task.record_report(&first, bearer.as_bytes(), acknowledgement.clone())
        .expect("retry after the reservation replays");
    assert!(task.run().expect("new run").report().is_none());

    let conflicting: Report =
        serde_json::from_value(serde_json::json!({"blocked": {"summary": "Different."}})).unwrap();
    assert_eq!(
        task.record_report(&first, bearer.as_bytes(), conflicting),
        Err(CommandError::ReportAlreadyReceived)
    );
}

#[test]
fn an_acknowledgement_accepted_before_release_replays_after_release_and_the_next_reservation() {
    let (mut task, obs) = working();
    let bearer = start(
        &mut task,
        &obs,
        Role::Worker,
        "worker",
        "Build the greeting.",
    );
    let first = instance(&task);
    task.record_send(&first, 1).expect("record the send");
    let running = host(&task, obs.clone(), RunState::Running);
    task.command(
        Command::Hold("Hold for a check.".into()),
        &operator(),
        &running,
    )
    .expect("hold the running worker");

    // The worker acknowledges while the hold stands, and the reply is lost.
    let acknowledgement: Report =
        serde_json::from_value(serde_json::json!({"blocked": {"summary": "Held: acknowledged."}}))
            .unwrap();
    task.record_report(&first, bearer.as_bytes(), acknowledgement.clone())
        .expect("accept the acknowledgement under the hold");
    task.record_report(&first, bearer.as_bytes(), acknowledgement.clone())
        .expect("identical retry before release replays");

    // The planner releases, which revokes the reported run.
    task.command(
        Command::ReleaseNote("Keep the old check.".into()),
        &operator(),
        &running,
    )
    .expect("release after the acknowledgement");
    assert!(task.hold().is_none());
    assert!(task.run().is_some_and(nucleus_core::Run::revoked));

    // The retry after release still replays, though the run is revoked.
    task.record_report(&first, bearer.as_bytes(), acknowledgement.clone())
        .expect("retry after release replays");

    let ended = host(&task, obs.clone(), RunState::Ended);
    assert_eq!(task.reconcile(&ended), Action::Advance(Phase::Working));
    let idle = retained(obs.clone(), "worker", RetainedThread::Queueable);
    start(&mut task, &idle, Role::Worker, "worker", "Resume.");
    assert_ne!(instance(&task), first);

    task.record_report(&first, bearer.as_bytes(), acknowledgement)
        .expect("retry after the next reservation replays");
    assert!(task.run().expect("new run").report().is_none());
    let conflicting: Report =
        serde_json::from_value(serde_json::json!({"blocked": {"summary": "Different."}})).unwrap();
    assert_eq!(
        task.record_report(&first, bearer.as_bytes(), conflicting),
        Err(CommandError::ReportAlreadyReceived)
    );
}
