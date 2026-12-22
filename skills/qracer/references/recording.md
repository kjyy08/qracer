# Session recording (`qracer record`)

## Supported scope

- Only prepared sessions are recorded: `qracer record start --session ID`.
- macOS: needs `--allow-system-capture` and an already granted Screen Recording permission. It is bound to **one** native window, and the OS recording indicator appears. Only the inside of that window is captured, so interaction that moves outside the window (other apps, other windows, the desktop, the menu bar, popups outside the window) is not in the video.
- web: captures the viewport of the browser qracer launched (headless included) frame by frame via CDP. Recording connect or `attach=` browsers is not supported.
- VM, Windows, external adapters and macOS in-app pixel recording are `unsupported`.
- The desktop, microphone, audio and real user input are not captured. No encoder is installed automatically: `ffmpeg` with `libx264` and `ffprobe` must be on PATH.

## When to turn it on and off

- `record start` right before the actual interaction and `record stop` as soon as it ends. Do not record waiting or idle periods such as app launch waits, login preparation, time spent waiting for a human, or result cleanup. Video is real time, so waiting makes it longer and consumes the size limit.
- During recording, web `tab --switch` is refused with `invalid_args` (`tab_switch_while_recording`). Switch to other tabs after `record stop`, and record anew if needed.

```sh
qracer record start --session ID --fps 10 --max-seconds 180 --max-mb 128 [--allow-system-capture]
qracer record mark --session ID --label search-retry
qracer record status --session ID
qracer record stop --session ID
qracer cleanup --session ID
qracer record export --bundle /path/to/finalized-bundle --out /path/to/new-review
qracer record recover --bundle DIR --out NEW_DIR
```

- Defaults: 10 fps, 180 seconds, 128 MiB, 1280 pixels on the long side. Limits: 1–30 fps, 1–1800 seconds, 1–512 MiB.
- `record stop` is idempotent. There is one recording per daemon and one per session. Record other intervals in a new session.
- `cleanup` stops the recording before releasing the adapter and sealing the hashes. The result's `recording` has the video name, duration, frame and gap counts, and decode verification.
- Recording does not use snapshot generations or shot ids.

## Frames and gaps

`recordings/review.mp4` is a silent H.264 MP4. It keeps waiting time at its real length using frame deadlines on a monotonic clock. Each frame has one `kind: "frame"` line in `recordings/timeline.jsonl`, and along with `status`, `fill` states which image was actually encoded for that tick.

| `fill` | Encoded image | When |
|---|---|---|
| `source` | The frame the source delivered for this tick | `status`: `frame`, `unchanged_pixels`, `cached_recent`, `source_idle` |
| `held` | Reuses the previous tick's frame when that tick was a source frame within the same protection boundary (once a black tick intervenes, `black` until a new source frame) | Ordinary capture gaps: `scheduler_gap` (missed deadline), `frame_timeout`, `timeout` (sampler busy, stream restart), `no_new_frame`, `observation_uncertain` (covered window without a proven frame) |
| `black` | A fully black frame (RGB 0,0,0) | During protection (`protected`), after protection starts or ends until a new source frame arrives, before the first source frame, window off screen or minimized, black or empty source (`black_frame`, `blank_source`), stream stopped or interrupted, lost permission, unknown source |

- `synthetic_gap: true` means no new source frame was received for that tick. `held` is also a gap. In the summary (`summary.json`, `recording` of `cleanup`), `gap_frames` is the number of gaps, `held_gap_frames` how many of them were filled with the previous frame, and `scheduler_gap_frames` how many missed their deadline.
- A `held` image is not evidence that the app did not redraw in the meantime. Screen changes during a gap are not in the video. It only fills short capture gaps that occur while `act` sends input, so they do not flash black.
- Receiving a frame is not evidence that the app redrew either. Native recording records recent buffers as `cached_recent` and explicitly idle sources as `source_idle`, together with the original capture time and the growing age (`source_age_ms`). Identical pixels are distinguished from missing frames as `unchanged_pixels`. Streams and frames of unknown origin are never reused.
- web records the request start time as the lower bound of the capture time and the response receipt time as is. Only one request is in flight at a time, and captures taking longer than 500 ms are gaps. The browser frame-swap time may be a future display time, so it is used neither as capture time nor as grounds for protection.
- On macOS, overlap candidates and large covering candidates are recorded separately in `occlusion`. A complete frame of the bound window is not invalidated merely by an overlapping position.
- While a Flutter window is fully covered (`occlusion.fully_covered`), qracer keeps the app drawing in place and a tick counts only with a proven frame of the last second (`drawn_frame`, the app's frame number; `--reference macos`). Otherwise the tick is a `held` gap with `status: observation_uncertain`, never a captured frame, and `record start` fails with that reason. Without the app's Dart VM service a covered Flutter window cannot be recorded.
- Capture does not raise the target and does not include sibling windows, popups, other tabs or the desktop. Native positions are relative to the initial window position and are shown as synthetic information in the review.

## Timeline events

- Direct commands and `map run` use the same timeline: dispatch, pointer moves, press and release, wait start, condition results, errors, scene/run/step ids, PNG references.
- Pointer markers are evidence that synthetic input was sent. Adapter event times and daemon dispatch times are separate observations and do not prove that the app received the input at that moment. An app receipt time that was not observed (`app_received_at_ms`) is `null`.
- Pointer events carry process monotonic timestamps. The review uses that clock instead of estimating from the command start.
- If the input log is truncated, `eventsTruncated` is recorded, and the review shows the number of omitted events and does not connect the pointer path across the gap.
- Scene verdicts use only the existing step verdicts. Nothing is judged from the video.

## Sensitive data protection and recording

- Before showing a sensitive screen, run `record mark --session ID --kind sensitive-start` (or `protect start`, which works without recording too). From then on black frames are inserted before encoding, and `shot` is refused until `--kind sensitive-end` or `protect end` (this continues after recording ends).
- During protection, frames are always `black` even if a previous frame exists. Even a frame slot handled after protection ended because of processing delays is `black` if its display time falls within the protected interval. Each time protection starts or ends, a new boundary is created and the previous-frame buffer is cleared. So after `sensitive-end`, frames from before or during protection are never reused as `held`, and the gap until a new source frame arrives is black.
- A recording started in a protected session starts black, and frames captured for checking before the start are not encoded.
- Cached frames from before a boundary are filtered out by their original native sample time (conservatively converted to the monotonic clock) or the web capture request start time. Late callbacks, image conversion or network delivery never make an old frame usable.
- Step records and accessibility snapshots of the same interval have their text masked. PNGs and frames saved before that are not masked. Keep the originals private. Labels are opaque ASCII ids and must not contain typed text or addresses.

## Sealing, recovery and export

- Normal sealing re-muxes the completed fragments into a seekable fast-start MP4, checks the duration, then decodes the first, middle and last frames.
- If the encoder is cut off, a `review.partial.mp4` containing the completed fragments remains. For an unsealed bundle, `record recover --bundle DIR --out NEW_DIR` packages the remaining video separately as a partial file without changing the original. It does not restore missing frames or grant a `verified` verdict. It performs the same media verification and writes only relative paths and the filtered timeline. Even if verification fails, the partial result and the existing PNG evidence are kept.
- `record export` accepts only sealed bundles whose SHA-256 manifest matches, and writes outside the original. Open `review.html` locally to play it, jump to events or failures (5 seconds before the action starts), and view input markers and PNGs. Unverified results are shown separately. Frames with the same state are grouped into one span (separately if `fill` differs), keeping the end time, the last and maximum source age, and the frame count. No pointer is drawn on gap frames.
- Pointer positions are drawn using window-relative coordinates and the display area including letterboxing. Uncertain positions and pointer paths during protected intervals are not drawn.
- The exported manifest is independent, and the original files and hashes are unchanged. Raw steps, accessibility trees, target identity, input values, and console or network logs are not exported. Visually check videos and PNGs for personal data before sharing. Nothing is uploaded.
