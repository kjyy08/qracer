<h1 align="center">
  <img src="docs/assets/qracer-icon.svg" alt="qracer" width="64" valign="middle" /> qracer
</h1>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-0891B2?style=flat" alt="라이선스: Apache-2.0" /></a>
  <a href="rust-toolchain.toml"><img src="https://img.shields.io/badge/Rust-1.95%2B-6366F1?style=flat&amp;logo=rust&amp;logoColor=white" alt="Rust 1.95 이상" /></a>
  <img src="https://img.shields.io/badge/macOS%20%7C%20Windows%20%7C%20Linux%20%7C%20Web%20%7C%20VM-4493F8?style=flat-square" alt="대상: macOS, Windows, Linux, Web, VM" />
  <a href="Cargo.toml"><img src="https://img.shields.io/badge/version-v0.3.2-22D3EE?style=flat" alt="버전 0.3.2" /></a>
</p>

<p align="center">
  <sub><a href="README.md">English</a> · <b>한국어</b></sub>
</p>

<h2 align="center">AI 에이전트를 위한 실제 UI 검증.</h2>

<p align="center">
  qracer로 에이전트가 사용자의 화면을 빼앗지 않고 웹·macOS·Windows·VM 앱을 조작하고, 모든 동작을 <code>--expect</code>로 확인하며,<br />
  세션마다 위변조를 확인할 수 있는 증거 번들을 남깁니다. Rust 바이너리 하나, 제품 기능 지도, 그리고 사용법을 알려 주는 내장 스킬이면 충분합니다.
</p>

<h3 align="center"><a href="#설치"><ins>설치</ins></a> &nbsp;·&nbsp; <a href="#30초-빠른-시작"><ins>빠른 시작</ins></a> &nbsp;·&nbsp; <a href="#내장-에이전트-스킬"><ins>내장 스킬 →</ins></a></h3>

<p align="center">
  <img src="docs/assets/qracer-demo.gif" alt="qracer가 데모 릴리스 체크리스트에서 작업 입력, 항목 체크, 필터 전환, 모달 확인을 수행하는 장면" width="960" />
</p>

<p align="center"><sub>로컬 데모 페이지를 대상으로 실제 <code>qracer record</code> 세션을 녹화한 장면입니다(웹 어댑터, 헤드리스 Chrome). <code>act</code>로 클릭·입력·체크·필터 전환·모달 확인을 수행하고 각 단계를 <code>--expect</code>로 검증합니다. 포인터와 클릭 표시는 qracer가 보낸 마우스 이벤트를 받아 데모 페이지가 그린 것입니다.</sub></p>

## 기능

<table>
<tr>
<td width="50%" valign="middle">

### 백그라운드 동작, 포커스 탈취 없음

qracer는 사용자의 데스크톱이 아니라 대상 창·탭·VM에만 동작을 보냅니다. 포커스 정책은 기본이 엄격 모드라서, 전역 입력이나 전면 전환이 필요한 동작은 `--allow-foreground` 없이는 `focus_required`로 거절됩니다. macOS에서는 가상 포인터가 요소로 이동하고 사용자의 실제 커서는 그대로 있습니다. 웹 탭은 CDP, Windows 앱은 UI Automation 패턴, QEMU 게스트는 QMP 가상 HID로 조작합니다.

[포커스 정책](docs/adapter-contract.md#focus-policy) · [VM 가이드](docs/vm.md) · [문서 →](docs/adapter-contract.md)

</td>
<td width="50%">
  <a href="docs/adapter-contract.md#focus-policy"><img src="docs/assets/readme-features/background.png" alt="헤드리스 Chrome 탭의 버튼을 누른 qracer act 결과: targeted-input, 전면 전환 없음, verdict verified, expect 조건 충족" width="100%" /></a>
</td>
</tr>
<tr>
<td width="50%" valign="middle">

### 기능 지도와 변경 기반 선택

제품 기능을 마크다운 기능 파일과 TOML 씬으로 기술합니다. `qracer map init`은 정확한 소스 줄에서 코드 근거 초안을 만들고, `map validate`가 이를 검사하며, `map affected --git-diff BASE..HEAD`는 변경이 건드린 기능과 씬을 에이전트에게 알려 줍니다. `map run`과 `map promote`로 초안을 검증된 항목으로 올립니다.

[문서 →](docs/feature-map.md)

</td>
<td width="50%">
  <a href="docs/feature-map.md"><img src="docs/assets/readme-features/feature-map.png" alt="기능 지도 트리와, 파일 하나를 바꾼 Git diff가 건드린 기능·씬을 보여 주는 qracer map affected 출력" width="100%" /></a>
</td>
</tr>
<tr>
<td width="50%" valign="middle">

### 세대 참조와 위변조 확인 증거

스냅샷마다 `@1:e2` 같은 참조가 그 세대(generation)에 묶여 발급됩니다. 지난 세대의 참조로 동작하면 엉뚱한 요소를 누르는 대신 `stale_ref`로 거절합니다. `--expect`는 동작 뒤에 다시 관측하고, 모든 세션은 `steps.jsonl`, 스냅샷, 스크린샷, 그리고 모든 파일의 SHA-256을 담은 `manifest.json`을 남깁니다.

[증거 번들](docs/adapter-contract.md#evidence-bundle) · [문서 →](docs/protocol.md)

</td>
<td width="50%">
  <a href="docs/adapter-contract.md#evidence-bundle"><img src="docs/assets/readme-features/evidence.png" alt="스냅샷 참조, stale_ref 거절, 증거 번들 구조, SHA-256이 담긴 manifest.json 항목" width="100%" /></a>
</td>
</tr>
<tr>
<td width="50%" valign="middle">

### 실시간 녹화와 리뷰 플레이어

`qracer record start|mark|stop`은 준비된 웹 탭이나 macOS 창을 시각별 이벤트 인덱스와 함께 무음 실시간 H.264 MP4로 녹화합니다. `record export`는 증거 옆에 로컬 리뷰 플레이어를 만들고, `record recover`는 중단된 녹화를 별도 부분 파일로 보존합니다.

[문서 →](skills/qracer/references/recording.md)

</td>
<td width="50%">
  <a href="skills/qracer/references/recording.md"><img src="docs/assets/readme-features/recording.png" alt="녹화 프레임, 전달·표식 타임라인, 보호 구간을 보여 주는 리뷰 플레이어" width="100%" /></a>
</td>
</tr>
<tr>
<td width="50%" valign="middle">

### 민감정보 보호

비밀번호 등 시크릿 입력 칸은 항상 가려지고, 그 칸에 입력한 값은 저장되지 않습니다. 민감한 화면은 `qracer protect start|end`로 감싸면 PNG 캡처가 거절되고 녹화 프레임은 검게 채워집니다. macOS에서는 비공개 브라우징 창이 보이면 세션이 자동으로 보호됩니다.

[문서 →](skills/qracer/references/privacy.md)

</td>
<td width="50%">
  <a href="skills/qracer/references/privacy.md"><img src="docs/assets/readme-features/privacy.png" alt="로그인 화면의 비밀번호가 스냅샷과 단계 기록에서 가려지고, 보호 중 스크린샷이 거절되며 녹화 프레임이 검게 바뀌는 모습" width="100%" /></a>
</td>
</tr>
<tr>
<td width="50%" valign="middle">

### 내장 에이전트 스킬

에이전트 가이드가 바이너리 안에 들어 있어 실행 중인 버전과 항상 일치합니다. `qracer skills get qracer`로 출력하고, `--reference NAME`으로 참고 문서 하나를 출력합니다. 에이전트의 스킬 폴더에 넣으면 명령어, 포커스 규칙, 증거 보고 방법을 바로 전달할 수 있습니다.

[문서 →](skills/qracer/SKILL.md)

</td>
<td width="50%">
  <a href="skills/qracer/SKILL.md"><img src="docs/assets/readme-features/embedded-skill.png" alt="qracer --version, skills list, skills get 명령과 내장 참고 문서 목록" width="100%" /></a>
</td>
</tr>
</table>

**그 밖에 들어 있는 것:**

- **[사전 점검](docs/development-and-testing.md#cli-behavior-reference)**: `prepare --check-connect`, `--check-file`, `--check-observation`, `--check-expect`, `--check-target`으로 첫 동작 전에 준비 상태를 보고합니다.
- **[중복 전송 방지](docs/development-and-testing.md#cli-behavior-reference)**: `act --request-id`는 같은 요청을 두 번 보내지 않고, 씬 폴백은 `idempotent = true`로 선언한 단계만 반복합니다.
- **[프로필과 샌드박스](docs/profiles.md)**: `qracer profile`과 `qracer sandbox`로 포트·홈·캐시·서비스가 분리된 신뢰 테스트 환경을 띄웁니다.
- **[외부 어댑터](docs/adapter-contract.md#external-adapter-protocol)**: 실행 파일을 `$QRACER_HOME/config.toml`에 등록해 qracer에 내장되지 않은 대상도 조작합니다.
- **묶음 입력**: `act --actions`로 여러 입력을 검사된 동작 하나로 보냅니다.
- **탭과 사람 개입**: `qracer tab`은 세션이 연 팝업을 나열·전환하고, `qracer resume`은 사람이 앱을 쓴 뒤 입력을 이어 갑니다.
- **커버리지**: `qracer map coverage --min-verified`는 검증된 기능·요소·씬을 세고 기준 미달이면 실패합니다.
- **어디서나 기계 판독**: 모든 명령에 `--json`이 있고, 종료 코드는 `0` 성공, `1` 실행 실패, `2` 사용법·검증 오류, `3` 데몬 사용 불가입니다.

---

## 지원 대상과 에이전트

내장 어댑터와 외부 어댑터로 앱을 조작합니다.

<p>
  <a href="docs/adapter-contract.md#web-adapter"><kbd>Web · CDP</kbd></a> &nbsp;
  <a href="docs/adapter-contract.md#macos-adapter"><kbd>macOS · Accessibility</kbd></a> &nbsp;
  <a href="docs/adapter-contract.md#windows-adapter"><kbd>Windows · UI Automation</kbd></a> &nbsp;
  <a href="docs/vm.md"><kbd>QEMU VM · QMP</kbd></a> &nbsp;
  <a href="docs/adapter-contract.md#external-adapter-protocol"><kbd>External Adapter</kbd></a>
</p>

**셸 명령을 실행할 수 있는 모든 에이전트**에서 동작합니다. 내장 스킬만 넣어 주면 됩니다.

<p>
  <kbd>Claude Code</kbd> &nbsp;
  <kbd>Codex</kbd> &nbsp;
  <kbd>Antigravity</kbd> &nbsp;
  <kbd>Cursor</kbd> &nbsp;
  <kbd>+ any CLI agent</kbd>
</p>

---

## 설치

Rust 1.95 이상(edition 2024)이 필요합니다. 세션 녹화에는 `PATH`의 `ffmpeg`와 `ffprobe`도 필요합니다.

```sh
cargo install -j 4 --locked --path crates/qracer
```

릴리스 바이너리를 빌드해 `~/.cargo/bin/qracer`(`CARGO_HOME` 설정 시 `$CARGO_HOME/bin`)에 설치합니다. 해당 경로가 `PATH`에 없으면(cargo가 경고합니다) 전체 경로로 실행하거나 셸 프로필에 `export PATH="$HOME/.cargo/bin:$PATH"`를 추가하세요. 설치 없이 빌드만 하려면 `cargo build -j 4 --release -p qracer`를 실행합니다(`target/release/qracer` 생성).

## 30초 빠른 시작

```sh
qracer --version                      # 예: qracer 0.3.0 (ebb01ee 2026-12-17)
qracer skills get qracer              # 바이너리에 내장된 에이전트 가이드 출력

# 로컬 웹 페이지로 세션 열기. 세션 ID와 증거 폴더 경로를 출력합니다.
qracer prepare --adapter web --target http://127.0.0.1:4100
qracer snapshot --session <id>                        # @1:e2 같은 요소 참조
qracer act --session <id> --ref @1:e2 --op press --expect role=textbox
qracer shot --session <id> --out shot.png
qracer cleanup --session <id>                         # summary.json과 manifest.json 작성
```

이어서 제품 기능 지도를 만들고, 변경에 맞춰 검증 대상을 고릅니다.

```sh
qracer map init --repo . --surface web               # 새 기능 지도 미리보기(빈 저장소 포함)
qracer map validate --root qracer                    # 유효하면 0, 오류가 있으면 2
qracer map affected --repo app=. --git-diff main..HEAD
```

데몬은 첫 세션 명령에서 자동으로 뜹니다(`qracer daemon status`, `qracer daemon stop`).
`web`, `macos`(macOS), `windows`(Windows)는 내장되어 있고, `vm`과 외부 어댑터는 `$QRACER_HOME/config.toml`에 등록합니다.
설정 파일, `map init`·`map update` 옵션은 [처음 실행 상세(영문)](docs/development-and-testing.md#first-run-in-detail), 첫 씬 작성은 [기능 지도 가이드](docs/feature-map.md)를 참고하세요.

## 내장 에이전트 스킬

에이전트용 가이드는 [skills/qracer/SKILL.md](skills/qracer/SKILL.md)이며, [skills/qracer/references](skills/qracer/references)의 참고 문서와 함께 바이너리에 내장됩니다.
설치된 스킬 사본의 원본은 이 저장소이며, 에이전트 평가 프롬프트는 `skills/qracer/evals`에 있습니다.

```sh
mkdir -p ~/.agents/skills/qracer/references
qracer skills get qracer > ~/.agents/skills/qracer/SKILL.md
qracer skills get qracer --reference recording > ~/.agents/skills/qracer/references/recording.md
```

## 저장소 구조와 문서

| 경로 | 역할 |
|---|---|
| `crates/qracer-core` | 프로토콜, 어댑터 계약, 요소 참조, 기능 지도 저장소, 증거 번들(UI API 비의존) |
| `crates/qracer-daemon` | 상주 데몬: IPC 서버, 세션 테이블, 유휴 자동 종료 |
| `crates/qracer-adapter-web` | 웹 어댑터: Chrome DevTools Protocol(CDP)로 브라우저 실행·연결 제어 |
| `crates/qracer-adapter-macos` | macOS 어댑터: Accessibility API 및 ScreenCaptureKit(macOS 14+) |
| `crates/qracer-adapter-windows` | Windows 어댑터: UI Automation 및 GDI 캡처 |
| `crates/qracer-adapter-vm` | 로컬 QMP 게스트 프레임버퍼 및 가상 HID 입력 |
| `crates/qracer-adapter-external` | 연산마다 외부 실행 파일을 호출하는 어댑터 |
| `crates/qracer` | `qracer` 바이너리(CLI 및 내부 데몬 모드) |

| 문서 | 내용 |
|---|---|
| [docs/protocol.md](docs/protocol.md) | 데몬, 소켓, 와이어 형식, 오류 코드 |
| [docs/feature-map.md](docs/feature-map.md) | 기능·씬 파일, init/update/affected, 검증 코드 |
| [docs/adapter-contract.md](docs/adapter-contract.md) | 어댑터 트레이트, 기능 선언, 포커스 정책, 외부 어댑터, 증거 번들 |
| [docs/vm.md](docs/vm.md) | QMP 기반 QEMU 게스트 입력 |
| [docs/profiles.md](docs/profiles.md) | 신뢰 프로필과 샌드박스 |
| [docs/development-and-testing.md](docs/development-and-testing.md) | CLI 동작 상세, macOS 백그라운드 동작, 빌드와 실기 테스트(영문) |

## 기여하기

버그 제보, 수정, 새 어댑터 모두 환영합니다. 개발 환경, 규칙, PR 체크리스트는 [CONTRIBUTING.md](CONTRIBUTING.md)를 참고하세요. PR을 열기 전에 다음을 확인합니다.

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test -j 4
```

## 라이선스

qracer는 [Apache License, Version 2.0](LICENSE)을 따르는 무료 오픈소스입니다.
