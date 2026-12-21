use super::*;

impl SessionTable {
    pub async fn shot(&self, params: ShotParams) -> Result<ShotReply> {
        let handle = self.get(&params.session)?;
        let mut session = handle.lock().await;
        ensure_open(&session, &params.session)?;
        if session.bundle.is_protected() {
            let reasons: Vec<_> = session.bundle.protection().iter().collect();
            return Err(Error::new(
                ErrorCode::PermissionDenied,
                "PNG capture is disabled while sensitive data is protected; run qracer protect end when it is no longer on screen",
            )
            .with_details(json!({"reason": "protected_interval", "protection": reasons})));
        }
        let request = serde_json::to_value(&params).unwrap_or_default();
        let ts_start = now();
        let step_started = Instant::now();
        let mut adapter_ms = 0u64;
        let (rel, dest) = session.bundle.reserve_shot();
        let number = u64::from(session.bundle.shot_number());
        let generation = session.observation.generation();
        let result = async {
            support_check(&session.capabilities, "screenshot", "screenshots")?;
            let element = match &params.element_ref {
                Some(text) => Some(session.observation.resolve(&text.parse()?)?),
                None => None,
            };
            let adapter_started = Instant::now();
            let shot_result = session
                .adapter
                .screenshot(ShotRequest {
                    allow_system_capture: params.allow_system_capture,
                    session: session.context.clone(),
                    state: session.state.clone(),
                    element,
                    dest: dest.clone(),
                })
                .await;
            adapter_ms = adapter_started.elapsed().as_millis() as u64;
            let shot = shot_result?;
            if shot.path != dest {
                std::fs::copy(&shot.path, &dest).map_err(|e| {
                    Error::adapter_failed(format!(
                        "cannot copy screenshot {}: {e}",
                        shot.path.display()
                    ))
                })?;
            }
            let (bytes, sha256) = qracer_core::evidence::manifest::sha256_file(&dest)
                .map_err(|e| Error::adapter_failed(format!("screenshot was not written: {e}")))?;
            if bytes == 0 {
                return Err(Error::adapter_failed("screenshot file is empty"));
            }
            let annotated = match &shot.annotated {
                Some(path) => {
                    let wanted = qracer_core::adapter::annotated_path(&dest);
                    if *path != wanted {
                        std::fs::copy(path, &wanted).map_err(|e| {
                            Error::adapter_failed(format!(
                                "cannot copy annotated screenshot {}: {e}",
                                path.display()
                            ))
                        })?;
                    }
                    true
                }
                None => false,
            };
            let (width, height) = std::fs::read(&dest)
                .ok()
                .and_then(|data| png_size(&data))
                .ok_or_else(|| Error::adapter_failed("the screenshot is not a PNG"))?;
            let scale = shot.scale.or_else(|| {
                shot.window
                    .filter(|w| w.w > 0.0 && shot.region.is_none())
                    .map(|w| f64::from(width) / w.w)
            });
            let info = ShotInfo {
                number,
                width,
                height,
                scale,
                window: shot.window,
                window_id: shot.window_id,
                region: shot.region,
                sha256: sha256.clone(),
                annotated,
                capture: shot.capture,
            };
            Ok((bytes, sha256, info))
        }
        .await;
        let annotated_rel = format!("{}.annotated.png", rel.trim_end_matches(".png"));
        let mut artifacts = match &result {
            Ok((_, _, info)) if info.annotated => vec![rel.clone(), annotated_rel],
            Ok(_) => vec![rel.clone()],
            Err(_) => vec![],
        };
        if let Err(error) = &result {
            let _ = std::fs::remove_file(&dest);
            let _ = std::fs::remove_file(qracer_core::adapter::annotated_path(&dest));
            session
                .bundle
                .record_missing(rel.clone(), error.to_string());
        }
        let unchanged_since = result.as_ref().ok().and_then(|(_, sha256, _)| {
            session
                .latest_shot
                .as_ref()
                .filter(|last| &last.sha256 == sha256)
                .map(ShotInfo::id)
        });
        let meta = result.as_ref().ok().map(|(_, _, info)| ShotMeta {
            capture: info.capture.clone(),
            id: info.id(),
            width: info.width,
            height: info.height,
            scale: info.scale,
            window: info.window,
            region: info.region,
            taken_at: now(),
            generation,
            unchanged_since: unchanged_since.clone(),
            annotated: info.annotated,
        });
        if let Some(meta) = &meta {
            match session.bundle.write_shot_meta(&rel, &json!(meta)) {
                Ok(meta_rel) => artifacts.push(meta_rel),
                Err(error) => session
                    .bundle
                    .record_missing(format!("{rel} metadata"), error.to_string()),
            }
        }
        let timing_ms = json!({
            "total": step_started.elapsed().as_millis() as u64,
            "adapter": adapter_ms,
        });
        let result = result.map_err(|error| attach_error_timing(error, &timing_ms));
        session.record(
            "shot",
            request,
            ts_start,
            &result,
            StepFields {
                generation: Some(generation),
                artifacts,
                shot: meta.as_ref().map(|m| json!(m)),
                detail: Some(json!({"timing_ms": timing_ms})),
                ..StepFields::default()
            },
        );
        let (bytes, sha256, info) = result?;
        session.save_shot(info);
        Ok(ShotReply {
            session: params.session,
            path: dest.display().to_string(),
            bytes,
            sha256,
            meta: meta.expect("a returned shot has its metadata"),
            copied_to: None,
            warnings: session.take_warnings(),
            timing_ms: Some(timing_ms),
        })
    }
}
