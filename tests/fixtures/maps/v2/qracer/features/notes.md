+++
schema_version = 2
id = "notes"
title = "메모와 보내기"
surfaces = ["web"]
scenes = ["notes.create", "notes.send", "notes.click"]
status = "code-backed"
source = { repo = "fake-notes", paths = ["src/fake_adapter.rs"] }

[[elements]]
id = "notes.new"
find = { role = "button", name = "새 메모" }
source = "crates/qracer-core/src/fake_adapter.rs:180"
status = "code-backed"

[[elements]]
id = "notes.title"
find = { role = "textbox", name = "제목" }
entry = ["notes.new"]
status = "code-backed"

[[elements]]
id = "notes.compose"
find = { role = "group", name = "작성" }
status = "code-backed"

[[elements]]
id = "notes.send"
find = { role = "button", name = "보내기" }
within = "notes.compose"
status = "code-backed"

[[elements]]
id = "notes.quick-send"
find = { role = "button", name = "빠른 보내기" }
within = "notes.compose"
status = "code-backed"
+++

# 메모와 보내기

## 하위 기능

- 새 메모, 보내기

## 진입 경로 (사용자 관점)

창 위쪽 버튼.

## 조작 방법

"새 메모"를 누르면 제목 입력란이 생긴다.

## 함정

"보내기" 버튼은 작성 영역과 보관함에 둘 다 있다.
