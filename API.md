# Tern Companion v1 — Android ↔ host

One Android upstream: `http://127.0.0.1:7390` **through a private authenticated encrypted tunnel**. Do not bind either service to a LAN or forward 7391. Both servers are IPv4 loopback only. No cookies, browser origins or redirects. JSON is UTF-8, keys camelCase, numbers integers, timestamps `expiresAt` Unix milliseconds. Send `Content-Type: application/json` for JSON POSTs. Unknown request fields are rejected. IDs in URLs are one path segment, GitLab IDs positive integers. SHA = full lowercase 40 or 64 hex characters. All successes HTTP 200; no client retry of writes on lost replies.

## Start on the host

For a persistent installation, build `target/release/tern-companion`, stop the temporary launcher with `scripts/start-local.sh --stop`, install both `systemd/*.service` in `~/.config/systemd/user/`, then `systemctl --user daemon-reload` and `systemctl --user enable --now tern-companion-stt.service tern-companion.service`. Both units use guarded-run, restart independently and run from `~/dev/qol/workflow/tern-companion`. The broker reuses `~/.config/tern-companion/token` (0600) or generates it on first start. Do not start a second launcher alongside these units. Check `/v1/health` for readiness; an active unit alone does not mean that preload has completed.

- `stt-worker/gigaam_server.py --preload --idle-ttl 900` (run with a Python venv providing `numpy`, `onnx_asr`, `onnxruntime`, `aiohttp`; omit `--preload` for lazy loading). Offline HF snapshots under `$HF_HOME/hub` or `~/.cache/huggingface/hub`.
- Use [scripts/start-local.sh](README.md) or supply `TERN_COMPANION_TOKEN` (at least 32 random printable non-space ASCII bytes) to the binary. For enrollment only, set a **different** `TERN_PAIRING_TOKEN` of the same strength. Transfer secrets out of band. First successful registration consumes the grant, including an idempotent registration; further calls return `403 pairing_disabled`. Generate a fresh token for another device. `git`, `wt`, authenticated `glab` on host PATH. GitLab credentials stay on host. The server verifies the registered key, not Android hardware attestation: enroll only a trusted per-use biometric key.
- Send `Authorization: Bearer <TERN_COMPANION_TOKEN>` on every request **except `GET /v1/health` and `POST /v1/auth/pair-claim`**. Legacy registration additionally needs `X-Pairing-Token: <TERN_PAIRING_TOKEN>`. Never put the Bearer or legacy pairing token in URLs. A paired desktop shell is a separate authority; this gate cannot constrain arbitrary shell access.
- Work registry: `~/.config/agents/work-repos.yaml` (`version: 1`, `repos: [{id,path,remote,forge,default_branch,...}]`). Optional personal inventory: `~/.config/tern-companion/personal.yaml` with the same shape (`remote` optional), direct children of `~/dev/qol/workflow/` only, never allowed for GitLab. Use `forge: local` for unhosted repositories. Changes read on each request. Device keys: `~/.local/share/tern-companion/devices.json` (0600). To revoke, stop the broker, remove the device entry from this JSON object, restart and rotate a compromised bearer.

## Health, voice and inventory

- `GET /v1/health` → `{"ok":true,"stt":{"ok":true,"model":"gigaam-v4-e2e-rnnt","loaded":false}}`. Companion remains available with `"stt":{"ok":false}` if the worker is down. Worker `GET :7391/health` returns the inner object.
- `POST /v1/stt` → `{"ok":true,"text":"...","noSpeech":false,"durationMs":1600,"inferenceMs":48}`. Binary body ≤ 8 MiB: `audio/wav` (uncompressed PCM16 mono 16 kHz), `audio/pcm;rate=16000;channels=1` (signed PCM16 little endian), or `application/octet-stream` with `?format=pcm16le`. Optional `format=pcm16le` for raw PCM only. Same worker path on 7391. Empty PCM/zero-frame WAV, no detected speech or blank transcript → 200, `noSpeech:true`, `text:""`; leave the draft unchanged. Malformed WAV and odd PCM byte counts are errors. Silero checks presence without cropping clips under 18 s, segments longer audio with padding and stitches split prepositions / drops isolated phantom filler segments (`Oh.`, `Uh.`, `Um.`). VAD cannot identify a speaker or reliably exclude lyrics. `inferenceMs` includes VAD, not cold model load or upload.
- `POST /v1/rewrite` body `{"text":"...","mode":"fix|rephrase|enhance","context":{"cwd":"...","repo":"...","branch":"...","harness":"omp|agy|carly","paneTitle":"...","recentSummary":"..."}}` (`context` optional, all fields optional). `mode: "enhance"` applies deterministic glossary rules from `~/.config/tern-companion/voice-profile.yaml`, auto-discovers repos (`work-repos.yaml`, `personal.yaml`, `~/dev/{qol/workflow,qol/linux,ai}/*`) and skills, isolates `omp --model @smol --system-prompt ... --no-context-files --no-lsp --no-title`, and enforces path/URL/`~/`/`@ref`/`/cmd`/`--flag`/`[Image #N]`/negation/anti-execution guardrails.
- Voice Studio endpoints (Bearer-authenticated):
  - `GET /v1/voice/profile` → `{ok,profile,catalog:{repos,skills},profilePath}` (creates default `voice-profile.yaml` with `0600` on first read).
  - `PUT /v1/voice/profile` → replaces validated profile (`glossary ≤ 400`, `llm.thinking ∈ off|minimal|low|medium`).
  - `POST /v1/voice/glossary` body `{"op":"upsert","entry":{...}}` or `{"op":"delete","canonical":"...","alias":"..."}`.
  - `GET /v1/voice/history?limit=50` → bounded local log (`~/.local/state/tern-companion/voice-history.jsonl`, max 500 entries).
  - `POST /v1/voice/feedback` body `{"id":"...","userFinal":"...","saveGlossary":{...}?}`.
  - `POST /v1/voice/test` body `{"text":"...","context":{...}?,"skipLlm":false}` → dry-run diagnostics (`deterministicFix`, `matchedRules`, `resolvedRepo`, `systemPromptChars`, `enhanced`, `latencyMs`, `guardrailError`).
- One slot: `429 stt_busy` if occupied; `503 stt_busy` on inference/proxy deadline. The slot stays occupied until native inference exits. Worker upload limit 15 s, worker budget 35 s including upload, broker→worker 40 s. Allow ≥45 s after phone upload. Retry only on explicit request; `503 stt_unavailable` means unreachable/invalid worker. Never auto-send text.
- `GET /v1/projects` → `{"ok":true,"projects":[{"id":"demo","path":"/repo","forge":"gitlab","defaultBranch":"dev","worktrees":[{"branch":"feature","path":"/repo-wt","headSha":"…","dirty":false}]}]}`. Detached branch = null; unavailable inventory = empty worktrees and `inventoryError` string on that project. Never send a filesystem path as a GitLab target.
- `GET /v1/projects/demo` → `{"ok":true,"project":{"id":"demo","path":"/repo","forge":"gitlab","defaultBranch":"dev","worktrees":[]},"fetchedAt":1790000000}`. Same project shape as list, `fetchedAt` is the scan completion time in **Unix seconds** (not challenge milliseconds). Unknown ID → `404 not_found`. Registry read on each request; list and detail coalesce scans per repo for 4 s. Push, merge and tag invalidate that repo immediately after the write. Never use cached state for authorization.

## One-time phone pairing

With the user service running, run **`scripts/pair-open.py` locally**. It replaces the prior grant over `~/.config/tern-companion/control.sock` (0600, private 0700 directory, same UID checked on both ends). Only `--control` mode exposes this socket, with pairing initially disabled. No code file, server restart, bearer output or HTTP enable route. The CLI prints `Pair code: 482-915` and `Pair link: tern://cockpit-pair?code=482915` (example only). Do not redirect this output to logs. For the temporary launcher instead use `scripts/start-local.sh --pair`. A QR encoder can use the link verbatim. Keep it private: anyone with tunnel access and the code can claim the shared Bearer and replace a device key. The Android app must use its already trusted host, not a host or URL supplied by a link. Do not send the link to external QR services.

`POST /v1/auth/pair-claim` — no Authorization header, `Content-Type: application/json`, up to 4096 bytes, exactly these three strings:

```json
{"code":"482915","deviceId":"poco","publicKeySpkiB64":"<Base64 X.509 SPKI DER P-256>"}
```

`200 OK`, `Cache-Control: no-store`:

```json
{"ok":true,"deviceId":"poco","bearerToken":"<current host Bearer>"}
```

Keep leading zeroes; ASCII spaces and hyphens are ignored. The grant lasts 600 seconds from opening the session (broker startup for `--pair`), not from first use. Wrong codes 1–4 → `403 invalid_pairing_code`; fifth → `403 pairing_locked`, then `403 pairing_disabled`. The budget is shared across devices and connections. Disabled, expired and already claimed codes all return `403 pairing_disabled`. Invalid JSON/fields → `400 invalid_request`; invalid device or SPKI → `400 invalid_device` / `invalid_public_key`; no device is written. A successful claim or legacy registration consumes both grants. Only a code claim permits replacing an existing device key, invalidating pending challenges for that device. Never log the response. If it is lost, start a new pairing session.

`--pair` passes `TERN_COMPANION_PAIRING_CODE` (six ASCII digits) and the explicit `--pair` flag to the binary. Environment alone does not enable claims. The launcher writes `~/.config/tern-companion/pairing-code` (0600); it is removed on consumption, lockout, expiry or shutdown. `scripts/start-local.sh --rotate-token [--pair]` starts with a new Bearer and invalidates **all** old Bearer copies, not the registered keys. Stop the previous instance first. Rebinding alone does not revoke a lost phone's Bearer.

## Device and signed actions

1. `POST /v1/auth/register-device` body `{"deviceId":"poco","publicKeySpkiB64":"…"}` → `{"ok":true,"deviceId":"poco"}`. P-256 X.509 SPKI DER, standard padded Base64, no line breaks. Same key is idempotent, replacement refused. Device IDs: 1–96 ASCII alphanumeric, `.`, `_`, `-`.
2. `POST /v1/auth/challenge` body `{"deviceId":"poco","action":"gitlab:merge_mr","targetId":"demo!42","expectedHeadSha":"…"}` → `{"ok":true,"challengeId":"…","nonce":"…","canonicalPayload":"<nonce>|gitlab:merge_mr|demo!42|<sha>","expiresAt":1790000000000}`. TTL 60 s. Challenge is bound to the exact device/action/target/SHA. Check the returned text against the **locally composed intended action** before prompting.
3. Sign exactly the UTF-8 bytes `nonce|action|targetId|expectedHeadSha` (no newline) with Android Keystore `SHA256withECDSA` through `BiometricPrompt.CryptoObject(Signature)` on each use. Send the **flat** fields `{"deviceId":"poco","nonce":"…","expectedHeadSha":"…","signatureDerB64":"…"}` plus the fields below. Signature = standard padded Base64 of ASN.1 DER, not raw r||s. `challengeId` is diagnostic only. The first verification attempt consumes the nonce, even on failure. Restart invalidates all challenges.

| POST route | action | targetId (literal separators) | additional JSON fields |
|---|---|---|---|
| `/v1/gitlab/push-mr` | `gitlab:push_mr` | `demo:branch:DEV-example` | `"repo":"demo","branch":"DEV-example"` |
| `/v1/gitlab/mrs/demo/42/merge` | `gitlab:merge_mr` | `demo!42` | none |
| `/v1/gitlab/tags` | `gitlab:create_tag` | `demo:release-1.2.3` | `"repo":"demo","tagName":"release-1.2.3","ref":"dev"` |
| `/v1/gitlab/jobs/demo/91/play` | `gitlab:play_job` | `demo#91` | none |

## GitLab reads and writes

Only work-registry `forge: gitlab` projects. All writes require a signature, including branch push. No automatic merge, tag or deploy after the preceding step.

For `gitlab:push_mr`, `POST /v1/auth/challenge` validates the allowlist, dev target, source branch, unique live worktree, exact HEAD, cleanliness and push URL **before issuing any nonce**. On `409 dirty_worktree` open native Git Changes; on `409 stale_head_sha` refresh and review again. Do not prompt for biometrics on error. The signed push repeats all checks and pushes the reviewed object, not a moving branch.

- `GET /v1/gitlab/mrs?repo=demo&state=opened` (`repo` required; `state` defaults to `opened`, also `closed`, `merged`, `all`) → `{"ok":true,"mrs":[MR]}`. MR = `{repo, iid, title, state, draft, author, sourceBranch, targetBranch, headSha, webUrl, updatedAt, pipeline}`. Author = username. Pipeline is null if GitLab omits it, otherwise `{id,status,sha,refName,webUrl}`. List status never authorizes a merge.
- `GET /v1/gitlab/mrs/demo/42/diff` → `{ok,repo,iid,headSha,baseSha,truncated,files:[{oldPath,newPath,newFile,deletedFile,renamedFile,diff}]}`. Diff = unified patch text. Do not present truncated data as full review. Re-review on SHA change.
- Push: `expectedHeadSha` = clean linked worktree commit for the named branch. Only a non-default source into configured `dev`, no force. Existing open MR reused or new one titled with the branch. → `{ok,repo,branch,headSha,created,mr:MR}`. If creation fails after push, inspect remote branch/MRs first.
- Merge: `expectedHeadSha` = reviewed MR source SHA. Open non-draft MR targeting configured `dev`, successful head pipeline for that SHA. → `{ok,merged:true,mergeCommitSha,devHeadSha,suggestedNextTag}`. `mergeCommitSha` and suggested tag may be null. `devHeadSha` is read back, not inferred; if dev moved, review before tagging. Suggested tag increments the highest release-/v/plain semver patch, not an instruction to release.
- Tag: `ref` must equal the configured default branch, SHA must be its current HEAD. Creates tag on that exact SHA. → `{ok,repo,tagName,refName,commitSha,pipeline}`. Pipeline summary or null (CI skipped, asynchronous or unavailable); do not recreate the tag. `GET /v1/gitlab/pipelines/demo/123` → `{ok,repo,id,sha,status,refName,webUrl,jobs:[{id,name,stage,status,manual,playable,webUrl}]}`. Includes retried jobs; `playable` reflects manual status and any explicit server restriction, not a guarantee of GitLab permissions.
- Play: `expectedHeadSha` = job commit SHA. Job must still be manual/playable. → `{ok,repo,jobId,name,status,commitSha,webUrl}`. Playing is not pipeline success; refresh pipeline.

### Local STT evaluation

Run `scripts/bench-stt.py /private/samples.jsonl` under guarded-run, with one `{"wav":"relative.wav","text":"Не отправляй"}` per line, same WAV format as above. Empty reference = background. No recordings uploaded or transcripts printed. `--denoise` additionally scores the same clips with `noisereduce` if already installed in the worker venv; no automatic installs. `baseline` and optional `denoised` report corpus `wer`/`cer` ratios (case folded, ё→е, punctuation ignored, CER excludes spaces), `negationRecall` by per-clip token counts, `addedNegations`, `background` and `falseSpeech`; undefined ratios are null. Negation counts do not prove semantic equivalence.

### Validation and verification

No `Content-Encoding`. MR patch output is capped at 64 files and 65,536 UTF-8 bytes per file, with `truncated` set on a cap, GitLab omission flag or count mismatch. Source branch ≤192 bytes; first character ASCII alphanumeric, slash-separated segments of 1–96 ASCII letters/digits/`._-`, no leading/trailing dots, `..` or `.lock` suffix. Not `HEAD`, `main`, `master` or `dev`. Origin push URL must match the registry exactly. Tags use the same syntax without slash, ≤64 bytes. One mutation at a time; a challenge is not a reservation on GitLab. Protected branches, tags, environments and CI approval rules must also be enforced on GitLab.

`cargo test --locked --offline --all-targets -j1 -- --test-threads=1 --include-ignored --nocapture` runs the offline mock suite and the explicitly opted-in live local ASR integration. Requires both ports free, the existing venv and model cache, plus a Git checkout. Never runs GitLab writes.

## Errors

`{"ok":false,"error":"stale_head_sha"}`. Stable string codes. Never infer that a mutation did not run from a transport error. On timeout/502 after submission, refresh branch/MR/tag/job state before any new authorization.

- 400 `invalid_request`, `invalid_device`, `invalid_public_key`, `invalid_action`, `invalid_target`, `invalid_sha`, `invalid_branch`, `invalid_tag`, `invalid_state`, `invalid_audio`, `invalid_wav`, `invalid_format`.
- 401 `unauthorized`, `unknown_device`, `invalid_signature`; 403 `forbidden`, `pairing_disabled`, `invalid_pairing_code`, `pairing_locked`, `repo_not_allowlisted`, `ref_not_allowed`, `challenge_binding_mismatch`.
- 404 `not_found`, `worktree_not_found`; 405 `method_not_allowed`; 408 `upload_timeout`.
- 409 `device_key_conflict`, `challenge_not_found_or_replayed`, `stale_head_sha`, `pipeline_not_green`, `mr_not_mergeable`, `job_not_playable`, `dirty_worktree`, `remote_mismatch`, `ambiguous_worktree`, `operation_pending`; 410 `challenge_expired`.
- 413 `audio_too_large`, `request_too_large`; 415 `unsupported_media_type`, `unsupported_pcm`, `unsupported_wav`; 429 `busy` (challenge capacity), `stt_busy`.
- 500 `device_store_error`, `registry_error`; 502 `gitlab_error`, `git_error`, `invalid_upstream_response`; 503 `stt_unavailable`, `inference_failed`, `stt_busy`; 504 `upstream_timeout`.
