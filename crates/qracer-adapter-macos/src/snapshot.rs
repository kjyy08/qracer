use super::*;

impl MacosAdapter {
    pub(super) async fn read_fingerprint(
        &self,
        live: &Live,
        req: &FingerprintRequest,
    ) -> Result<Value> {
        let stamp = live.app.stamp;
        Self::check_process(stamp)?;
        let selector = live.target.window.clone();
        let bound_window_id = live.bound_window_id;
        let (key, generation, element) = (self.key, req.generation, req.element);
        // Like a snapshot: no cached read is reused while a person's input
        // pauses the session or the window is fully covered. The paused
        // state is read, not polled: the action's own check consumes input.
        let paused = intervention::with(key, |t| t.paused().is_some()).unwrap_or(false);
        let covered =
            live.reuses_reads(false) && !paused && self.check_occlusion(live).await?.covered;
        let reuse = live.reuses_reads(covered) && !paused;
        let (print, reads) = ax::run(
            self.config.timeout(),
            "reading the fingerprint",
            move |world| -> Step<(Value, Value)> {
                let app = ax::application(stamp.pid);
                let one = |element: &CFRetained<AXUIElement>| -> Step<Value> {
                    window_guard::checked(element, "reading the fingerprint", || {
                        let mut budget = Budget::new(1, 0, PRINT_TIME);
                        Ok(ax::walk(element, &mut budget, Scope::All)
                            .map(|walk| json!({"digest": tree::attrs_digest(&walk.root.attrs)}))
                            .unwrap_or_else(|code| json!({"readable": false, "ax_error": code})))
                    })
                };
                let mut print = json!({
                    "windows": ax::elements_attribute(&app, "AXWindows").map(|w| w.len()).ok(),
                });
                // How the window was read is a diagnostic, not part of what
                // the app shows: kept out of the compared fingerprint.
                let mut window_reads = Value::Null;
                print["window"] =
                    match target_window_bound(&app, selector.as_ref(), bound_window_id) {
                        Ok(window) => {
                            window_guard::checked(
                                &window,
                                "reading the fingerprint window",
                                || Ok(()),
                            )?;
                            let mut budget = Budget::new(PRINT_NODES, PRINT_DEPTH, PRINT_TIME);
                            match walk_reusing(
                                world,
                                key,
                                reuse,
                                &window,
                                Vec::new(),
                                &mut budget,
                                Scope::Content,
                            ) {
                                Ok((walk, reads)) => {
                                    let (nodes, digest) = tree::digest(&walk.root);
                                    let timed_out = budget.cuts().contains(&tree::Cut::Time);
                                    window_reads = reads;
                                    json!({
                                        "nodes": nodes,
                                        "digest": digest,
                                        "comparable": !timed_out,
                                        "window_number": ax::window_id(&window),
                                    })
                                }
                                Err(code) => json!({"comparable": false, "ax_error": code}),
                            }
                        }
                        Err(_) => json!({"present": false}),
                    };
                print["focus"] = match ax::element_attribute(&app, "AXFocusedUIElement") {
                    Ok(Some(focused))
                        if selector.is_some()
                            && target_window_bound(&app, selector.as_ref(), bound_window_id)
                                .ok()
                                .is_some_and(|window| {
                                    window_of(&focused, "checking fingerprint scope")
                                        .ok()
                                        .is_none_or(|owner| owner != window)
                                }) =>
                    {
                        json!({"outside_window_scope": true})
                    }
                    Ok(Some(focused)) => one(&focused)?,
                    Ok(None) => json!({"none": true}),
                    Err(_) => json!({"comparable": false}),
                };
                if let Some(element) = element {
                    print["element"] = match world.element(key, generation, element) {
                        Ok(found) => one(&found)?,
                        Err(_) => json!({"comparable": false}),
                    };
                }
                Ok((print, window_reads))
            },
        )
        .await?
        .map_err(|failure| self.resolve(stamp, failure))?;
        if !reads.is_null() {
            self.note(json!({"ax_reads": reads, "read_by": "fingerprint"}));
        }
        Ok(print)
    }

    pub(super) async fn take_snapshot(
        &self,
        live: &mut Live,
        req: &SnapshotRequest,
    ) -> Result<Snapshot> {
        let stamp = live.app.stamp;
        Self::check_process(stamp)?;
        // Taken before the proof of drawing: a person's input during it is
        // later than what the proof shows.
        if self.watch_person(None).await.is_some() {
            self.release_steady_activation(live).await;
        }
        let watched = intervention::with(self.key, |t| t.observation_token());
        let mut occlusion = self.read_occlusion(live).await?;
        self.prove_drawing(live, &mut occlusion).await;
        self.prove_by_rebuilt_tree(live, &mut occlusion).await?;
        self.note_occlusion(&occlusion);
        let stale = occlusion.stale();
        let semantics_before = self.app_semantics(live).await;
        // After a person's input, only a full fresh read shows what they
        // did: nothing cached before it is reused.
        let paused = intervention::with(self.key, |t| t.paused().is_some()).unwrap_or(false);
        if paused {
            live.changes.invalidate();
            if occlusion.covered {
                self.release_steady_activation(live).await;
            }
        }
        let max_nodes = req
            .max_nodes
            .map_or(self.config.max_nodes, |n| n.min(self.config.max_nodes))
            .max(1);
        let max_depth = req
            .depth
            .map_or(self.config.max_depth, |d| d.min(self.config.max_depth));
        let time = self.config.snapshot_timeout();
        let scope = req.scope.unwrap_or_default();
        let key = self.key;
        let generation = req.generation;
        let slack = self.config.ax_timeout() * 2 + Duration::from_secs(1);
        let started = Instant::now();
        let job = WalkJob {
            key,
            generation,
            pid: stamp.pid,
            window: live.target.window.clone(),
            bound_window_id: live.bound_window_id,
            limits: (max_nodes, max_depth, time),
            scope,
            pending: false,
            reuse: live.reuses_reads(occlusion.covered) && !paused,
        };
        let first = job.clone();
        let (mut root, mut cuts, mut skipped, reads) =
            ax::run(time + slack, "the snapshot", move |world: &mut World| {
                walk_into(world, &first)
            })
            .await?
            .map_err(|f| self.resolve(stamp, f))?;
        let left = time.saturating_sub(started.elapsed());
        let baseline = live.healthy_nodes.baseline(scope);
        let before = live.healthy_nodes.last_view(scope).cloned();
        let mut problem = if stale {
            None
        } else {
            tree_problem(live, &root, scope, cuts.is_empty())
        };
        if problem.is_none() {
            live.recovery_tried = false;
        } else if !live.recovery_tried && left > LADDER_POLL {
            live.recovery_tried = true;
            let toolkit_ladder = live.toolkit.ladder();
            let (names, toggle) = match (live.laddered, toolkit_ladder.is_empty()) {
                (false, _) => (GENERIC_LADDER, false),
                (true, false) => (toolkit_ladder, true),
                (true, true) => (GENERIC_LADDER, true),
            };
            match self
                .ladder(live, names, toggle, left.min(LADDER_LIMIT))
                .await
            {
                Ok(ladder) => self.note(json!({
                    "accessibility_ladder": ladder,
                    "reason": problem,
                    "note": "the window showed no usable content, so the app was asked to rebuild its accessibility tree",
                })),
                Err(error) if error.details["reason"] == "window_minimized" => return Err(error),
                Err(error) => self.note(json!({"accessibility_ladder_failed": error.message})),
            }
            let left = time.saturating_sub(started.elapsed());
            if !left.is_zero() {
                let second = WalkJob {
                    limits: (max_nodes, max_depth, left),
                    pending: true,
                    reuse: false,
                    ..job
                };
                let again = ax::run(left + slack, "the snapshot", move |world: &mut World| {
                    walk_into(world, &second)
                })
                .await;
                match again {
                    Ok(Ok(second)) => {
                        (root, cuts, skipped, _) = second;
                        ax::post(move |world| {
                            if let Some(table) = world.pending.remove(&key) {
                                world.sessions.insert(key, table);
                            }
                        });
                        problem = tree_problem(live, &root, scope, cuts.is_empty());
                        if problem.is_none() {
                            live.recovery_tried = false;
                        }
                    }
                    Ok(Err(Failure::Other(error)))
                        if error.details["reason"] == "window_minimized" =>
                    {
                        ax::post(move |world| {
                            world.pending.remove(&key);
                        });
                        return Err(error);
                    }
                    _ => ax::post(move |world| {
                        world.pending.remove(&key);
                    }),
                }
            }
        }
        if let Some(reason) = problem.filter(|r| *r != "empty_window" || live.recovery_tried) {
            self.note(json!({
                "tree_collapsed": reason,
                "nodes": tree::node_count(&root),
                "baseline": baseline,
                "recovery_tried": live.recovery_tried,
                "note": "the app's accessibility tree does not match its window; refs may be stale, so check with a shot",
            }));
        }
        let shrink = (!stale && problem.is_none() && cuts.is_empty())
            .then(|| tree::shrink(baseline, before.as_ref(), &root))
            .flatten();
        if let Some(shrink) = shrink {
            let size = |s: Option<(f64, f64)>| s.map(|(w, h)| json!({"w": w, "h": h}));
            self.note(json!({
                "tree_shrunk": "node_count_halved",
                "nodes": shrink.nodes,
                "baseline": baseline,
                "window_size_changed": shrink.window_size_changed,
                "window_size": {"before": size(shrink.size_before), "after": size(shrink.size_after)},
                "labels": shrink.labels,
                "new_labels": shrink.new_labels,
                "note": "40-50% of the recent maximum in this window and almost no label that the previous snapshot lacked: part of the tree may be missing; window_size_changed is null when either size was not observed",
            }));
        }
        if root.children.is_empty() {
            self.note(json!({
                "empty_tree": true,
                "note": "the app exposes no accessibility elements below its root; this is not the same as an app without UI",
            }));
        }
        if !cuts.is_empty() {
            self.note(json!({
                "truncated_by": cuts.iter().map(|c| c.reason()).collect::<Vec<_>>(),
            }));
        }
        if !skipped.is_empty() {
            self.note(json!({"elements_skipped": skipped.len(), "ax_errors": skipped}));
        }
        if !reads.is_null() {
            self.note(json!({"ax_reads": reads}));
        }
        let mut root = tree::convert(&root);
        let mut tree_unproven = false;
        if live.toolkit == Toolkit::Flutter && !stale && problem.is_none() {
            let after = self.app_semantics(live).await;
            let (compared, unproven) = match (&semantics_before, &after) {
                (Some(before), Some(after)) => {
                    let complete = cuts.is_empty() && skipped.is_empty();
                    let compared = crate::semantics::compare(&mut root, before, after, complete);
                    let differs = compared.tree_differs();
                    (compared, differs.then_some("accessibility_tree_differs"))
                }
                _ => (
                    crate::semantics::withhold_unfocused_values(&mut root),
                    occlusion
                        .needs_app_semantics()
                        .then_some("app_semantics_unavailable"),
                ),
            };
            if let Some(unproven) = unproven {
                tree_unproven = true;
                self.note(json!({
                    "stale": true,
                    "unproven": unproven,
                    "difference": compared.evidence(),
                    "note": "the accessibility tree was not confirmed to show what the app's own semantics hold; the engine may have rejected an update and kept an earlier screen",
                }));
            }
            if compared.values_unverified > 0 {
                self.note(json!({
                    "text_values_unverified": compared.values_unverified,
                    "note": "Flutter hands a text field's value to the accessibility tree only while the field has the accessibility focus; values not confirmed to be the app's are left out and are in platform.ax_value as the tree has them, and platform.text_fields_missing counts the fields that the tree lacks altogether",
                }));
            }
        }
        // A person's input during the walk voids it as the observation that
        // allows resuming.
        if self.watch_person(None).await.is_some() {
            self.release_steady_activation(live).await;
        }
        if let Some(token) = watched {
            let paused = intervention::with(self.key, |t| {
                // A covered window may not show what the person did.
                let counted = if occlusion.counts_for_resume() && !tree_unproven {
                    t.observed(token, generation)
                } else {
                    if !tree_unproven {
                        t.covered(token, generation);
                    }
                    false
                };
                t.paused().map(|pause| {
                    json!({
                        "paused": true,
                        "intervention": pause.evidence,
                        "interventions": pause.interventions,
                        "observed_generation": pause.observed,
                        "counts_for_resume": counted,
                        "next": if pause.observed.is_some() { json!(["resume"]) } else { json!(["snapshot", "resume"]) },
                    })
                })
            });
            if let Some(paused) = paused.flatten() {
                self.note(json!({"user_intervention": paused}));
            }
        }
        let root = if live.toolkit == Toolkit::Flutter {
            self.note(json!({"expanded_state_unreliable": true, "source":"macos_ax", "note":"Flutter AXExpanded can remain false after the app expands a node; raw values are in platform.ax_expanded, and expanded/collapsed states are omitted only inside Flutter content"}));
            tree::without_unreliable_expanded(root)
        } else {
            root
        };
        Ok(Snapshot {
            root,
            truncated: !cuts.is_empty(),
            state: None,
        })
    }
}
