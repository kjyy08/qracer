use crate::output::Output;
use clap::{Args, Subcommand};
use qracer_core::{Error, Result};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

#[derive(Debug, Args)]
pub struct RecordArgs {
    #[command(subcommand)]
    command: RecordCommand,
}

#[derive(Debug, Subcommand)]
enum RecordCommand {
    Start {
        #[arg(long)]
        session: String,
        #[arg(long, default_value_t = 10)]
        fps: u32,
        #[arg(long, default_value_t = 180)]
        max_seconds: u64,
        #[arg(long, default_value_t = 128)]
        max_mb: u64,
        #[arg(long)]
        allow_system_capture: bool,
    },
    Mark {
        #[arg(long)]
        session: String,
        #[arg(long)]
        label: Option<String>,
        #[arg(long, default_value = "mark", value_parser = ["mark", "sensitive-start", "sensitive-end"])]
        kind: String,
    },
    Status {
        #[arg(long)]
        session: String,
    },
    Stop {
        #[arg(long)]
        session: String,
    },
    Export {
        #[arg(long)]
        bundle: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
    Recover {
        #[arg(long)]
        bundle: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
}

pub async fn run(args: RecordArgs, out: &Output) -> i32 {
    let args = match args.command {
        RecordCommand::Export { bundle, out: dest } => {
            return print_result(export(&bundle, &dest).await, out);
        }
        RecordCommand::Recover { bundle, out: dest } => {
            return print_result(recover(&bundle, &dest).await, out);
        }
        command => RecordArgs { command },
    };
    let params = match args.command {
        RecordCommand::Start {
            session,
            fps,
            max_seconds,
            max_mb,
            allow_system_capture,
        } => {
            json!({"action":"start", "session":session, "fps":fps, "max_seconds":max_seconds, "max_mb":max_mb, "allow_system_capture":allow_system_capture})
        }
        RecordCommand::Mark {
            session,
            label,
            kind,
        } => json!({"action":"mark", "session":session, "label":label, "kind":kind}),
        RecordCommand::Status { session } => json!({"action":"status", "session":session}),
        RecordCommand::Stop { session } => json!({"action":"stop", "session":session}),
        RecordCommand::Export { .. } | RecordCommand::Recover { .. } => unreachable!(),
    };
    match super::session::call::<Value>("record", params).await {
        Ok(data) => out.success(&data, || serde_json::to_string_pretty(&data).unwrap()),
        Err(error) => out.failure(&error),
    }
}

fn print_result(result: Result<Value>, out: &Output) -> i32 {
    match result {
        Ok(data) => out.success(&data, || serde_json::to_string_pretty(&data).unwrap()),
        Err(error) => out.failure(&error),
    }
}

fn io_error(error: impl std::fmt::Display) -> Error {
    Error::adapter_failed(format!("evidence export failed: {error}"))
}

struct ExportDirectory {
    path: PathBuf,
    committed: bool,
}

impl std::ops::Deref for ExportDirectory {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.path
    }
}

impl Drop for ExportDirectory {
    fn drop(&mut self) {
        if !self.committed {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

fn output_dir(bundle: &Path, out: &Path) -> Result<ExportDirectory> {
    let bundle = bundle.canonicalize().map_err(io_error)?;
    let parent = out
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let parent = parent.canonicalize().map_err(io_error)?;
    if parent.starts_with(&bundle) {
        return Err(Error::invalid_args(
            "derived files must be outside the evidence bundle",
        ));
    }
    let dest = parent.join(
        out.file_name()
            .ok_or_else(|| Error::invalid_args("output directory needs a name"))?,
    );
    std::fs::create_dir(&dest).map_err(io_error)?;
    let directory = ExportDirectory {
        path: dest,
        committed: false,
    };
    qracer_daemon::private::restrict(&directory.path).map_err(io_error)?;
    Ok(directory)
}

fn copy_artifact(bundle: &Path, out: &Path, name: &str) -> Result<()> {
    let rel = Path::new(name);
    if rel
        .components()
        .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return Err(Error::invalid_args("unsafe artifact path"));
    }
    let source = bundle.join(rel);
    let metadata = std::fs::symlink_metadata(&source).map_err(io_error)?;
    if !metadata.is_file()
        || source
            .canonicalize()
            .map_err(io_error)?
            .strip_prefix(bundle)
            .is_err()
    {
        return Err(Error::invalid_args("artifact escapes its evidence bundle"));
    }
    let dest = out.join(rel);
    qracer_daemon::private::create_dir_all(dest.parent().unwrap()).map_err(io_error)?;
    std::fs::copy(source, &dest).map_err(io_error)?;
    qracer_daemon::private::restrict(&dest).map_err(io_error)
}

fn public_value(mut value: Value) -> Value {
    match &mut value {
        Value::Object(map) => {
            map.retain(|key, _| {
                ![
                    "evidence_dir",
                    "video_path",
                    "output_dir",
                    "diagnostics",
                    "encoder_stderr",
                    "root",
                    "request",
                    "target",
                    "target_identity",
                ]
                .contains(&key.as_str())
            });
            for child in map.values_mut() {
                *child = public_value(std::mem::take(child));
            }
        }
        Value::Array(values) => {
            for child in values {
                *child = public_value(std::mem::take(child));
            }
        }
        Value::String(text) => {
            let windows = text.as_bytes().get(1) == Some(&b':')
                && text
                    .as_bytes()
                    .get(2)
                    .is_some_and(|b| *b == b'\\' || *b == b'/');
            if text.starts_with('/')
                || windows
                || ["/Users/", "/private/var/", "/var/folders/", "file://"]
                    .iter()
                    .any(|part| text.contains(part))
            {
                *text = "[redacted_path]".into();
            }
        }
        _ => {}
    }
    value
}

fn read_timeline(path: &Path, partial: bool) -> Result<Vec<Value>> {
    let bytes = std::fs::read(path).map_err(io_error)?;
    let lines: Vec<_> = bytes.split(|b| *b == b'\n').collect();
    let mut events = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        match serde_json::from_slice::<Value>(line) {
            Ok(event) => events.push(public_value(event)),
            Err(_) if partial && index + 1 == lines.len() && !bytes.ends_with(b"\n") => {
                events.push(json!({"kind":"timeline_incomplete","at_ms":events.last().and_then(|e|e["at_ms"].as_u64())}));
            }
            Err(error) => return Err(io_error(error)),
        }
    }
    Ok(events)
}

fn compact_events(events: Vec<Value>) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for mut event in events {
        if event["kind"] == "frame" {
            let equivalent = out.last().is_some_and(|prior| {
                prior["kind"] == "frame"
                    && [
                        "status",
                        "geometry",
                        "occlusion",
                        "source_dimensions",
                        "synthetic_gap",
                        "fill",
                        "source_error_code",
                    ]
                    .iter()
                    .all(|key| prior[*key] == event[*key])
            });
            if equivalent {
                let prior = out.last_mut().unwrap();
                prior["span_end_pts_ms"] = event["pts_ms"].clone();
                prior["span_end_at_ms"] = event["at_ms"].clone();
                prior["span_frames"] = json!(prior["span_frames"].as_u64().unwrap_or(1) + 1);
                prior["source_age_last_ms"] = event["source_age_ms"].clone();
                prior["source_age_max_ms"] = json!(
                    prior["source_age_max_ms"]
                        .as_u64()
                        .unwrap_or(0)
                        .max(event["source_age_ms"].as_u64().unwrap_or(0))
                );
                prior["last_sequence"] = event["sequence"].clone();
                continue;
            }
            event["span_end_pts_ms"] = event["pts_ms"].clone();
            event["span_end_at_ms"] = event["at_ms"].clone();
            event["span_frames"] = json!(1);
            event["source_age_last_ms"] = event["source_age_ms"].clone();
            event["source_age_max_ms"] = event["source_age_ms"].clone();
        }
        out.push(event);
    }
    out
}

fn safe_artifact(bundle: &Path, name: &str) -> Result<PathBuf> {
    let rel = Path::new(name);
    if rel
        .components()
        .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return Err(Error::invalid_args("unsafe artifact path"));
    }
    let path = bundle.join(rel);
    if !std::fs::symlink_metadata(&path)
        .map_err(io_error)?
        .is_file()
        || !path.canonicalize().map_err(io_error)?.starts_with(bundle)
    {
        return Err(Error::invalid_args("unsafe recording artifact"));
    }
    Ok(path)
}

struct ReviewPlan {
    bundle: PathBuf,
    video: String,
    review: Value,
    files: Vec<qracer_core::evidence::ManifestEntry>,
}

fn load_review(bundle: &Path) -> Result<ReviewPlan> {
    let bundle = bundle.canonicalize().map_err(io_error)?;
    if !qracer_core::evidence::manifest::verify(&bundle)
        .map_err(io_error)?
        .is_empty()
    {
        return Err(Error::adapter_failed(
            "evidence manifest does not match; export refused",
        ));
    }
    let entries: Vec<qracer_core::evidence::ManifestEntry> =
        serde_json::from_slice(&std::fs::read(bundle.join("manifest.json")).map_err(io_error)?)
            .map_err(io_error)?;
    let summary: Value = serde_json::from_slice(
        &std::fs::read(safe_artifact(&bundle, "recordings/summary.json")?).map_err(io_error)?,
    )
    .map_err(io_error)?;
    let name = match summary["video"].as_str() {
        Some("review.mp4") => "review.mp4",
        Some("review.partial.mp4") => "review.partial.mp4",
        _ => return Err(Error::invalid_args("unknown recording video name")),
    };
    let video = format!("recordings/{name}");
    if entries
        .iter()
        .filter(|e| e.path == video && e.bytes > 0)
        .count()
        != 1
    {
        return Err(Error::adapter_failed(
            "recording video is absent or ambiguous in the manifest",
        ));
    }
    for required in [
        "recordings/summary.json",
        "recordings/timeline.jsonl",
        video.as_str(),
    ] {
        if entries.iter().filter(|e| e.path == required).count() != 1 {
            return Err(Error::adapter_failed(
                "recording artifact is not uniquely listed in the manifest",
            ));
        }
        safe_artifact(&bundle, required)?;
    }
    let events = compact_events(read_timeline(
        &bundle.join("recordings/timeline.jsonl"),
        false,
    )?);
    let files: Vec<_> = entries
        .into_iter()
        .filter(|e| e.path == video || e.path.starts_with("shots/") && e.path.ends_with(".png"))
        .collect();
    let (_, source_manifest_sha256) =
        qracer_core::evidence::manifest::sha256_file(&bundle.join("manifest.json"))
            .map_err(io_error)?;
    let review = json!({"schema_version":2,"source_manifest_sha256":source_manifest_sha256,"summary":public_value(summary),"events":events,"artifacts":files.iter().map(|e|&e.path).collect::<Vec<_>>(),"excluded":["steps.jsonl","snapshots","target identity","input values","console and network logs"],"privacy_review":"required_before_sharing","uploaded":false});
    Ok(ReviewPlan {
        bundle,
        video,
        review,
        files,
    })
}

fn review_html(review: &Value, video: &str) -> Result<String> {
    let json = serde_json::to_string(review)
        .map_err(io_error)?
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026");
    Ok(REVIEW_HTML
        .replace("VIDEO_PATH", video)
        .replace("REVIEW_DATA", &json))
}

fn materialize_review(plan: ReviewPlan, out: &Path) -> Result<Value> {
    let mut dest = output_dir(&plan.bundle, out)?;
    for file in &plan.files {
        copy_artifact(&plan.bundle, &dest, &file.path)?;
        let (bytes, sha256) = qracer_core::evidence::manifest::sha256_file(&dest.join(&file.path))
            .map_err(io_error)?;
        if bytes != file.bytes || sha256 != file.sha256 {
            return Err(Error::adapter_failed("artifact changed during export"));
        }
    }
    if !qracer_core::evidence::manifest::verify(&plan.bundle)
        .map_err(io_error)?
        .is_empty()
    {
        return Err(Error::adapter_failed(
            "source evidence changed during export",
        ));
    }
    std::fs::write(
        dest.join("review.html"),
        review_html(&plan.review, &plan.video)?,
    )
    .map_err(io_error)?;
    std::fs::write(
        dest.join("review.json"),
        serde_json::to_vec_pretty(&plan.review).map_err(io_error)?,
    )
    .map_err(io_error)?;
    for name in ["review.html", "review.json"] {
        qracer_daemon::private::restrict(&dest.join(name)).map_err(io_error)?;
    }
    let entries = qracer_core::evidence::manifest::build(&dest).map_err(io_error)?;
    std::fs::write(
        dest.join("manifest.json"),
        serde_json::to_vec_pretty(&entries).map_err(io_error)?,
    )
    .map_err(io_error)?;
    qracer_daemon::private::restrict(&dest.join("manifest.json")).map_err(io_error)?;
    dest.committed = true;
    Ok(
        json!({"review":dest.join("review.html"),"artifacts":plan.review["artifacts"],"privacy_review":"required_before_sharing","original_manifest_unchanged":true}),
    )
}

async fn export(bundle: &Path, out: &Path) -> Result<Value> {
    let mut plan = load_review(bundle)?;
    let validation = qracer_daemon::inspect_recording_video(
        &plan.bundle.join(&plan.video),
        plan.review["summary"]["duration_ms"].as_u64(),
    )
    .await?;
    plan.review["media_validation"] = validation;
    materialize_review(plan, out)
}

async fn recover(bundle: &Path, out: &Path) -> Result<Value> {
    let bundle = bundle.canonicalize().map_err(io_error)?;
    if bundle.join("manifest.json").exists() {
        return Err(Error::invalid_args(
            "a finalized bundle must be exported, not recovered",
        ));
    }
    let source = bundle.join("recordings/review.partial.mp4");
    if !std::fs::symlink_metadata(&source)
        .map_err(io_error)?
        .is_file()
        || source
            .canonicalize()
            .map_err(io_error)?
            .strip_prefix(&bundle)
            .is_err()
    {
        return Err(Error::invalid_args("unsafe partial recording"));
    }
    let events = read_timeline(&safe_artifact(&bundle, "recordings/timeline.jsonl")?, true)?;
    let original = qracer_core::evidence::manifest::sha256_file(&source).map_err(io_error)?;
    let mut dest = output_dir(&bundle, out)?;
    let video = dest.join("recovered.partial.mp4");

    qracer_daemon::remux_recording_video(&source, &video).await?;
    let validation = qracer_daemon::inspect_recording_video(&video, None).await?;
    if qracer_core::evidence::manifest::sha256_file(&source).map_err(io_error)? != original {
        return Err(Error::adapter_failed(
            "recording changed during recovery; stop its owner first",
        ));
    }
    let timeline = events
        .iter()
        .map(serde_json::to_string)
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(io_error)?
        .join("\n")
        + "\n";
    std::fs::write(dest.join("timeline.jsonl"), timeline).map_err(io_error)?;
    qracer_daemon::private::restrict(&dest.join("timeline.jsonl")).map_err(io_error)?;
    let result = json!({"state":"partial","video":"recovered.partial.mp4","timeline":"timeline.jsonl","original_unchanged":true,"reason":"interrupted_recording","verification":"not_promotable","playback_validation":validation,"privacy_review":"required_before_sharing"});
    std::fs::write(
        dest.join("recovery.json"),
        serde_json::to_vec_pretty(&result).map_err(io_error)?,
    )
    .map_err(io_error)?;
    qracer_daemon::private::restrict(&dest.join("recovery.json")).map_err(io_error)?;
    dest.committed = true;
    Ok(
        json!({"state":"partial","video":video,"recovery":result,"original_unchanged":true,"verification":"not_promotable"}),
    )
}

const REVIEW_HTML: &str = r##"<!doctype html><html lang="ko"><meta charset="utf-8"><title>QRacer session review</title><style>
body{font:15px system-ui;background:#13171d;color:#edf0f7;margin:24px;max-width:1200px}video{max-width:100%;max-height:65vh;background:black}button,a{color:inherit}button{padding:6px 10px;background:#273449;border:1px solid #56677d;border-radius:6px;margin:3px}li{padding:3px}small{color:#b7c6dd}img{max-width:180px;max-height:120px;margin:5px}#position{border:1px solid #56677d;padding:8px;white-space:pre-wrap}</style>
<h1>세션 검토</h1><p>대상 창·탭만 촬영한 무음 영상. 검은 공백과 화면 수신 지연은 아래 기록을 확인하세요. 공유 전 영상과 PNG의 민감 정보를 검수하세요.</p>
<p><button id="play">검토 영상 재생</button><button id="middle">중간 탐색</button><button id="end">끝 탐색</button></p><div style="position:relative;display:inline-block;max-width:100%"><video id="video" controls preload="metadata" src="VIDEO_PATH" style="display:block;width:auto;height:auto;max-width:100%;max-height:65vh"></video><canvas id="pointer" style="position:absolute;inset:0;width:100%;height:100%;pointer-events:none"></canvas></div><p id="playback" role="status">영상 준비 중</p><p id="status"></p><p id="position">상대 창 위치는 합성 정보이며 바탕 화면을 촬영하지 않습니다.</p><h2>시각별 기록</h2><ol id="events"></ol><h2>PNG</h2><div id="shots"></div>
<script id="data" type="application/json">REVIEW_DATA</script><script>

const data=JSON.parse(document.getElementById('data').textContent);
const video=document.getElementById('video'), events=document.getElementById('events');
const playback=document.getElementById('playback');
const frameEvents=data.events.filter(e=>e.kind==='frame');
const pointerSteps=data.events.filter(e=>e.kind==='step'&&e.pointer_events?.length&&!e.pointer_redacted);
document.getElementById('status').textContent=JSON.stringify(data.summary);
video.onloadedmetadata=()=>playback.textContent='영상 준비됨 '+video.duration.toFixed(3)+'초';
video.onplaying=()=>playback.textContent='재생됨';
video.onseeked=()=>playback.textContent='탐색됨 '+video.currentTime.toFixed(3)+'초';
video.onerror=()=>playback.textContent='재생 실패';
document.getElementById('play').onclick=()=>video.play();
document.getElementById('middle').onclick=()=>{video.pause();video.currentTime=video.duration/2};
document.getElementById('end').onclick=()=>{video.pause();video.currentTime=Math.max(0,video.duration-0.2)};
function uncertain(e){return e.condition_status==='unverified'||e.verification?.verdict==='unknown'}
function failed(e){return e.returned===false||e.condition_met===false||['not_met','unchanged'].includes(e.verification?.verdict)}
function eventTime(e){
  if(e.kind==='step') return e.dispatch_at_ms??e.started_at_ms??e.at_ms??0;
  return e.pts_ms??e.at_ms??0;
}
function seekEvent(e,end=false){
  const t=end?(e.span_end_pts_ms??eventTime(e)):eventTime(e);
  const lookback=e.kind==='step'&&(failed(e)||uncertain(e))?5000:0;
  video.currentTime=Math.max(0,Math.min(video.duration||Infinity,(t-lookback)/1000));
  video.play();
}
for(const e of data.events){
  const row=document.createElement('li'), button=document.createElement('button');
  const state=(failed(e)?' 실패':'')+(uncertain(e)?' 미확인':'')+(e.delivery?.status==='not_dispatched'?' 미전송':'')+(e.input_omissions?.length?' 입력 기록 일부 생략':'');
  const span=e.span_frames>1?' ~ '+(e.span_end_pts_ms/1000).toFixed(2)+'s ('+e.span_frames+'프레임)':'';
  button.textContent=(eventTime(e)/1000).toFixed(2)+'s'+span+' '+e.kind+' '+(e.status??e.action??e.op??e.label??'')+(e.seq?' #'+e.seq:'')+state;
  button.onclick=()=>seekEvent(e);row.append(button);
  if(e.span_frames>1){
    const end=document.createElement('button');end.textContent='구간 끝 보기';end.onclick=()=>seekEvent(e,true);row.append(end);
  }
  const detail=document.createElement('small');
  detail.textContent=JSON.stringify({scene:e.scene,input:e.input_path,delivery:e.delivery,result:e.verification,condition:e.condition_status,met:e.condition_met,reobservation:e.reobservation,input_omissions:e.input_omissions,age_first_ms:e.source_age_ms,age_last_ms:e.source_age_last_ms,age_max_ms:e.source_age_max_ms,occlusion:e.occlusion});
  row.append(detail);events.append(row);
}
for(const name of data.artifacts.filter(n=>n.endsWith('.png'))){
  const a=document.createElement('a'),img=document.createElement('img');a.href=name;img.src=name;img.alt=name;a.append(img);document.getElementById('shots').append(a);
}
const canvas=document.getElementById('pointer'),ctx=canvas.getContext('2d');
function frameAt(ms){return frameEvents.filter(e=>(e.pts_ms??e.at_ms)<=ms).at(-1)}
function contentRect(frame,width,height){
  const w=frame?.source_dimensions?.width??frame?.geometry?.w;
  const h=frame?.source_dimensions?.height??frame?.geometry?.h;
  if(!(w>0&&h>0))return null;
  const scale=Math.min(width/w,height/h);
  return {x:(width-w*scale)/2,y:(height-h*scale)/2,w:w*scale,h:h*scale};
}
function draw(){
  canvas.width=video.videoWidth||1280;canvas.height=video.videoHeight||720;
  const now=video.currentTime*1000,frame=frameAt(now),rect=contentRect(frame,canvas.width,canvas.height);
  if(frame&&!frame.synthetic_gap&&rect){
    for(const e of pointerSteps){
      const dims=e.pointer_geometry;
      if(dims&&frame.geometry&&(Math.abs(dims.width-frame.geometry.w)>1||Math.abs(dims.height-frame.geometry.h)>1))continue;
      const start=e.dispatch_at_ms??e.adapter_invoked_at_ms;
      if(start==null)continue;
      const points=e.pointer_events.filter(p=>Number.isFinite(p.x)&&Number.isFinite(p.y)&&p.x>=0&&p.x<=1&&p.y>=0&&p.y<=1&&(p.at_ms??start+(p.t_ms??0))<=now&&now-(p.at_ms??start+(p.t_ms??0))<700);
      if(!points.length)continue;
      ctx.strokeStyle='#54d5ff';ctx.lineWidth=3;ctx.beginPath();
      let segment=null;
      for(const p of points){const x=rect.x+p.x*rect.w,y=rect.y+p.y*rect.h;(p.segment??0)===segment?ctx.lineTo(x,y):ctx.moveTo(x,y);segment=p.segment??0}
      ctx.stroke();
      const p=points.at(-1),x=rect.x+p.x*rect.w,y=rect.y+p.y*rect.h;
      ctx.fillStyle=/[Pp]ress|[Dd]own/.test(p.type)?'#ffae42':'#54d5ff';
      ctx.beginPath();ctx.arc(x,y,10,0,Math.PI*2);ctx.fill();ctx.fillStyle='white';ctx.font='18px system-ui';ctx.fillText('합성 입력 전송',x+14,y-12);
    }
  }
  requestAnimationFrame(draw);
}
draw();
video.ontimeupdate=()=>{
  const f=frameAt(video.currentTime*1000);
  const age=f?.status==='source_idle'?(f.source_age_ms??0)+Math.max(0,Math.min(video.currentTime*1000,f.span_end_pts_ms??video.currentTime*1000)-(f.pts_ms??0)):null;
  document.getElementById('position').textContent='합성 상대 창 위치·크기: '+JSON.stringify(f?.geometry??null)+' / 화면 상태: '+(f?.status??'미관측')+' / 채움: '+(f?.fill??'미기록')+' / 겹침 후보: '+JSON.stringify(f?.occlusion??null)+' / 수신 경과: '+(age==null?JSON.stringify({first:f?.source_age_ms,last:f?.source_age_last_ms,max:f?.source_age_max_ms}):Math.round(age)+'ms');
};
</script></html>"##;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_tokens_in_labels_are_data_and_idle_spans_keep_their_end_age() {
        let events = compact_events(vec![
            json!({"kind":"frame","status":"source_idle","pts_ms":0,"at_ms":0,"source_age_ms":510}),
            json!({"kind":"frame","status":"source_idle","pts_ms":44000,"at_ms":44000,"source_age_ms":44510}),
            json!({"kind":"frame","status":"source_idle","pts_ms":88000,"at_ms":88000,"source_age_ms":88510}),
            json!({"kind":"mark","label":"VIDEO_PATH"}),
            json!({"kind":"mark","label":"REVIEW_DATA"}),
        ]);
        assert_eq!(events[0]["span_end_pts_ms"], 88000);
        assert_eq!(events[0]["source_age_max_ms"], 88510);
        assert_eq!(events[0]["source_age_last_ms"], 88510);
        let review = json!({"events":events});
        let html = review_html(&review, "recordings/review.mp4").unwrap();
        let encoded = html
            .split("<script id=\"data\" type=\"application/json\">")
            .nth(1)
            .unwrap()
            .split("</script>")
            .next()
            .unwrap();
        let decoded: Value = serde_json::from_str(encoded).unwrap();
        assert_eq!(decoded["events"][1]["label"], "VIDEO_PATH");
        assert_eq!(decoded["events"][2]["label"], "REVIEW_DATA");
        assert!(html.contains("src=\"recordings/review.mp4\""));
    }

    #[test]
    fn held_and_black_gaps_stay_separate_review_spans() {
        let events = compact_events(vec![
            json!({"kind":"frame","status":"frame","pts_ms":0,"synthetic_gap":false,"fill":"source"}),
            json!({"kind":"frame","status":"frame_timeout","pts_ms":100,"synthetic_gap":true,"fill":"held"}),
            json!({"kind":"frame","status":"frame_timeout","pts_ms":200,"synthetic_gap":true,"fill":"held"}),
            json!({"kind":"frame","status":"frame_timeout","pts_ms":300,"synthetic_gap":true,"fill":"black"}),
        ]);
        let fills: Vec<_> = events.iter().map(|e| e["fill"].as_str().unwrap()).collect();
        assert_eq!(fills, ["source", "held", "black"]);
        assert_eq!(events[1]["span_frames"], 2);
    }

    #[test]
    fn recovered_timeline_filters_stop_paths_and_private_encoder_diagnostics() {
        let event = public_value(
            json!({"kind":"stop","summary":{"state":"partial","video_path":"/private/source.mp4","evidence_dir":"/Users/fixture","diagnostics":{"encoder_stderr":"/Users/private"}},"location":"C:\\private\\file"}),
        );
        let encoded = event.to_string();
        assert!(!encoded.contains("/Users/"));
        assert!(!encoded.contains("/private/"));
        assert!(!encoded.contains("C:"));
        assert_eq!(event["summary"]["state"], "partial");
    }

    /// Files under `dir` whose bytes contain `needle`.
    fn files_with(dir: &Path, needle: &str) -> Vec<PathBuf> {
        let mut found = Vec::new();
        let mut pending = vec![dir.to_path_buf()];
        while let Some(dir) = pending.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    pending.push(path);
                } else if String::from_utf8_lossy(&std::fs::read(&path).unwrap()).contains(needle) {
                    found.push(path);
                }
            }
        }
        found
    }

    /// Writes a recorded session through the evidence storage boundary: an
    /// action whose value and expectation carry `mark`, under an explicit
    /// interval when `protected`, plus the recording artifacts the daemon
    /// leaves (timeline step events built from the stored steps). Returns
    /// the finalized bundle directory.
    fn recorded_bundle(root: &Path, mark: &str, protected: bool) -> PathBuf {
        use qracer_core::evidence::{BundleMeta, EvidenceBundle, TargetRecord, read_steps};
        use qracer_core::privacy::Reason;
        let mut bundle = EvidenceBundle::create(
            root,
            BundleMeta {
                session: qracer_core::session::SessionId::parse("S1").unwrap(),
                feature_id: None,
                scene_id: None,
                target: TargetRecord {
                    adapter: "web".into(),
                    identity: None,
                    version: None,
                },
            },
        )
        .unwrap();
        if protected {
            bundle.protect(Reason::Explicit);
        }
        let seq = bundle.next_seq();
        let snapshot = bundle
            .write_snapshot(&json!({"generation": 1, "root": {"ref": "@1:e1", "role": "textbox", "name": "Code", "value": mark}}))
            .unwrap();
        let step: qracer_core::evidence::StepRecord = serde_json::from_value(json!({
            "seq": seq, "ts_start": "t0", "ts_end": "t1", "session": "S1",
            "target": {"adapter": "web"}, "op": "act",
            "request": {"session": "S1", "op": "set-value", "ref": "@1:e1", "value": mark,
                        "expect": {"find": {"name": mark}, "state": "exists"},
                        "scene": {"id": "login.basic", "step": 1}},
            "result": {"returned": true},
            "detail": {"delivery": {"status": "adapter_returned"}, "value_after": mark},
            "condition": {"expectation": {"find": {"name": mark}, "state": "exists"}, "met": true},
            "artifacts": [snapshot],
        }))
        .unwrap();
        bundle.append_step(&step).unwrap();
        bundle.release();
        let recordings = bundle.dir().join("recordings");
        std::fs::create_dir_all(&recordings).unwrap();
        let mut timeline = vec![json!({"kind": "start", "at_ms": 0})];
        if protected {
            timeline.push(json!({"kind": "sensitive-start", "label": "login", "at_ms": 10}));
        }
        for stored in read_steps(bundle.dir()).unwrap() {
            timeline.push(json!({
                "kind": "step", "seq": stored.seq, "op": stored.op,
                "action": stored.request["op"], "scene": stored.request["scene"],
                "returned": stored.result.returned,
                "verification": stored.verification,
                "condition_met": stored.condition.as_ref().map(|c| c.met),
                "artifacts": stored.artifacts, "at_ms": 20,
            }));
        }
        let lines: Vec<String> = timeline.iter().map(Value::to_string).collect();
        std::fs::write(recordings.join("timeline.jsonl"), lines.join("\n") + "\n").unwrap();
        std::fs::write(recordings.join("review.mp4"), "fixture-video").unwrap();
        std::fs::write(
            recordings.join("summary.json"),
            json!({"state": "complete", "video": "review.mp4", "duration_ms": 30}).to_string(),
        )
        .unwrap();
        bundle.finalize().unwrap();
        bundle.dir().to_path_buf()
    }

    #[test]
    fn neither_a_protected_original_nor_its_shared_export_holds_the_synthetic_marker() {
        const MARK: &str = "SYNTH-SECRET-E5XP";
        let temp = tempfile::tempdir().unwrap();

        let control = recorded_bundle(&temp.path().join("control"), MARK, false);
        assert!(
            !files_with(&control, MARK).is_empty(),
            "control: an unprotected original stores the marker, so the scan can see it"
        );
        let control_out = temp.path().join("control-review");
        materialize_review(load_review(&control).unwrap(), &control_out).unwrap();
        assert!(
            files_with(&control_out, "login.basic").len() >= 2,
            "control: the export carries the timeline"
        );

        let original = recorded_bundle(&temp.path().join("protected"), MARK, true);
        let shared = temp.path().join("review");
        materialize_review(load_review(&original).unwrap(), &shared).unwrap();
        assert_eq!(
            files_with(&original, MARK),
            Vec::<PathBuf>::new(),
            "original"
        );
        assert_eq!(
            files_with(&shared, MARK),
            Vec::<PathBuf>::new(),
            "shared export"
        );
        assert!(
            !files_with(&shared, "login.basic").is_empty(),
            "the export still names the scene step"
        );
        assert!(
            qracer_core::evidence::manifest::verify(&original)
                .unwrap()
                .is_empty()
        );
        assert!(
            qracer_core::evidence::manifest::verify(&shared)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn export_keeps_original_hashes_and_excludes_raw_private_records() {
        let temp = tempfile::tempdir().unwrap();
        let bundle = temp.path().join("bundle");
        std::fs::create_dir_all(bundle.join("recordings")).unwrap();
        std::fs::create_dir(bundle.join("shots")).unwrap();
        std::fs::write(bundle.join("steps.jsonl"), "private-input-and-target").unwrap();
        std::fs::write(bundle.join("recordings/review.mp4"), "fixture-video").unwrap();
        std::fs::write(bundle.join("shots/0001.png"), "fixture-png").unwrap();
        std::fs::write(
            bundle.join("recordings/summary.json"),
            serde_json::to_vec(
                &json!({"state":"complete", "video":"review.mp4", "evidence_dir":bundle, "video_path":bundle.join("recordings/review.mp4")}),
            )
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            bundle.join("recordings/timeline.jsonl"),
            format!("{}\n{}\n", json!({"kind":"mark", "label":"</script><script>bad</script>", "at_ms":100}), json!({"kind":"stop", "summary":{"evidence_dir":bundle, "video_path":bundle.join("recordings/review.mp4")}})),
        )
        .unwrap();
        let manifest = qracer_core::evidence::manifest::build(&bundle).unwrap();
        std::fs::write(
            bundle.join("manifest.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        let original =
            qracer_core::evidence::manifest::sha256_file(&bundle.join("manifest.json")).unwrap();
        let out = temp.path().join("review");
        materialize_review(load_review(&bundle).unwrap(), &out).unwrap();
        assert!(!out.join("steps.jsonl").exists());
        assert!(
            qracer_core::evidence::manifest::verify(&out)
                .unwrap()
                .is_empty()
        );
        assert!(
            qracer_core::evidence::manifest::verify(&bundle)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            original,
            qracer_core::evidence::manifest::sha256_file(&bundle.join("manifest.json")).unwrap()
        );
        let html = std::fs::read_to_string(out.join("review.html")).unwrap();
        assert!(!html.contains("private-input-and-target"));
        assert!(!html.contains(bundle.to_str().unwrap()));
        assert!(!html.contains("</script><script>bad"));
        assert!(
            load_review(&bundle)
                .and_then(|plan| materialize_review(plan, &out))
                .is_err()
        );
        assert!(
            load_review(&bundle)
                .and_then(|plan| materialize_review(plan, &bundle.join("inside")))
                .is_err()
        );
        std::fs::write(bundle.join("shots/0001.png"), "tampered").unwrap();
        assert!(
            load_review(&bundle)
                .and_then(|plan| materialize_review(plan, &temp.path().join("tampered")))
                .is_err()
        );
        std::fs::remove_file(bundle.join("recordings/review.mp4")).unwrap();
        let entries = qracer_core::evidence::manifest::build(&bundle).unwrap();
        std::fs::write(
            bundle.join("manifest.json"),
            serde_json::to_vec(&entries).unwrap(),
        )
        .unwrap();
        assert!(
            load_review(&bundle).is_err(),
            "a matching manifest cannot replace the required video"
        );
    }
}
