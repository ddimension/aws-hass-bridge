"""WebRTC offer/answer for an HA camera entity, without trickle ICE (pure logic, no HA imports).

HA's camera API is asynchronous: `Camera.async_handle_async_webrtc_offer(offer_sdp, session_id,
send_message)` (camera/entity.py:274; lookup helper.py:14) sends first a `WebRTCAnswer` and later `WebRTCCandidate`
messages through `send_message` (camera/webrtc.py:64-92 message classes, `as_dict()["type"]` is
`answer` / `candidate` / `error`). Alexa's RTCSessionController wants one SDP answer, so we wait for the
answer, gather candidates for a short time and merge them into the SDP.
"""

from __future__ import annotations

import asyncio
import logging
import time
import uuid
from collections.abc import Callable
from typing import Any

DEFAULT_GATHER_MS = 1500
MAX_GATHER_MS = 3000
DEFAULT_BUDGET_MS = 2700  # total time of one offer; the bridge gives up at 3 s
MAX_BUDGET_MS = 3500
IDLE_MS = 300  # gathering ends after this long without a new candidate
SESSION_TTL_S = 3600
# fixed error texts: provider / exception text may contain stream URLs or credentials
MSG_FAILED = "camera offer failed"
MSG_WEBRTC = "camera WebRTC error"
MSG_UNAVAILABLE = "camera not available"
_LOGGER = logging.getLogger(__name__)


class CameraOfferError(Exception):
    """Short, secret-free message for the WebSocket error."""


def clamp_budget_ms(value: Any) -> int:
    if isinstance(value, bool) or not isinstance(value, int):
        return DEFAULT_BUDGET_MS
    return max(200, min(value, MAX_BUDGET_MS))


def clamp_gather_ms(value: Any) -> int:
    if isinstance(value, bool) or not isinstance(value, int):
        return DEFAULT_GATHER_MS
    return max(0, min(value, MAX_GATHER_MS))


def _lines(sdp: str) -> list[str]:
    return [line for line in sdp.replace("\r\n", "\n").replace("\r", "\n").split("\n") if line]


def _norm_candidate(raw: Any) -> str | None:
    """`candidate:...` without the `a=` prefix; None for empty (end of candidates) or garbage."""
    if not isinstance(raw, str):
        return None
    text = raw.strip()
    if text.startswith("a="):
        text = text[2:]
    return text if text.startswith("candidate:") else None


def insert_candidates(answer: str, candidates: list[tuple[str, int | None, str | None]]) -> str:
    """Merge `(candidate, sdp_m_line_index, sdp_mid)` into the answer (no `a=end-of-candidates` is added).

    The target section is the m-line index, else the one with that `a=mid`, else the first. Duplicates (also
    ones already in the SDP) are skipped. Output has CRLF line endings."""
    lines = _lines(answer)
    head: list[str] = []
    sections: list[list[str]] = []
    for line in lines:
        if line.startswith("m="):
            sections.append([line])
        elif sections:
            sections[-1].append(line)
        else:
            head.append(line)
    if not sections:
        raise CameraOfferError(MSG_WEBRTC)
    mids = [next((ln[6:] for ln in s if ln.startswith("a=mid:")), None) for s in sections]
    extra: list[list[str]] = [[] for _ in sections]
    seen = {ln for s in sections for ln in s}
    for cand, index, mid in candidates:
        text = _norm_candidate(cand)
        if text is None:
            continue
        line = f"a={text}"
        target = 0
        if isinstance(index, int) and not isinstance(index, bool) and 0 <= index < len(sections):
            target = index
        elif mid is not None and mid in mids:
            target = mids.index(mid)
        if line in seen:
            continue
        seen.add(line)
        extra[target].append(line)
    out = list(head)
    for section, add in zip(sections, extra, strict=True):
        out.extend(section + add)
    return "\r\n".join(out) + "\r\n"


def _candidate_fields(value: Any) -> tuple[str, int | None, str | None]:
    """From a WebRTCCandidate's `as_dict()["candidate"]` (camelCase or snake_case keys) or an object."""
    if isinstance(value, dict):
        return (
            value.get("candidate", ""),
            value.get("sdpMLineIndex", value.get("sdp_m_line_index")),
            value.get("sdpMid", value.get("sdp_mid")),
        )
    return (
        getattr(value, "candidate", ""),
        getattr(value, "sdp_m_line_index", None),
        getattr(value, "sdp_mid", None),
    )


async def negotiate(
    camera: Any,
    offer: str,
    session_id: str,
    gather_ms: int,
    budget_ms: int = DEFAULT_BUDGET_MS,
    idle_ms: int = IDLE_MS,
) -> str:
    """Run the offer through `camera` and return the answer; if it carries no candidates, the gathered ones
    are merged in.

    Total time is capped by `budget_ms` (the bridge has given up after that): no answer by then closes the
    session and raises. An answer with inline candidates is returned at once. Otherwise, after the answer,
    candidates are gathered until `gather_ms` passed, `idle_ms` went by
    without news, or the budget is used up (a late answer leaves less gather time). An error after a valid
    answer keeps the answer. On failure the session is closed and CameraOfferError (fixed text) raised."""
    queue: asyncio.Queue[Any] = asyncio.Queue()
    loop = asyncio.get_running_loop()

    def send_message(message: Any) -> None:
        # called inside the event loop by HA, but stay safe if a provider calls from a thread
        loop.call_soon_threadsafe(queue.put_nowait, message)

    task = asyncio.ensure_future(camera.async_handle_async_webrtc_offer(offer, session_id, send_message))
    start = time.monotonic()
    budget_end = start + budget_ms / 1000
    idle_s = idle_ms / 1000
    try:
        answer: str | None = None
        cands: list[tuple[str, int | None, str | None]] = []
        gather_end = budget_end
        last = start
        while True:
            now = time.monotonic()
            limit = gather_end
            if answer is not None:
                limit = min(limit, last + idle_s)
            if now >= limit:
                if answer is None:
                    _LOGGER.debug("camera offer: no answer within the budget")
                    raise CameraOfferError(MSG_FAILED)
                break
            getter = asyncio.ensure_future(queue.get())
            waiters: set[Any] = {getter} if task.done() else {getter, task}
            done, _ = await asyncio.wait(waiters, timeout=limit - now, return_when=asyncio.FIRST_COMPLETED)
            message = None
            if getter in done:
                message = getter.result()
            else:
                getter.cancel()
            if task in done and not task.cancelled() and task.exception() is not None:
                _LOGGER.debug("camera offer raised %s", type(task.exception()).__name__)
                if answer is None:
                    raise CameraOfferError(MSG_FAILED) from task.exception()
                break
            if message is None:
                continue
            data = message.as_dict()
            kind = data.get("type")
            last = time.monotonic()
            if kind == "error":
                _LOGGER.debug("camera WebRTC error message code=%s", data.get("code"))
                if answer is None:
                    raise CameraOfferError(MSG_WEBRTC)
                break
            if kind == "answer" and answer is None:
                answer = data.get("answer")
                if not isinstance(answer, str) or not answer.strip():
                    raise CameraOfferError(MSG_WEBRTC)
                if "a=candidate:" in answer:
                    # go2rtc puts its candidates into the answer; the trickled ones repeat them with
                    # extra fields plus STUN results. Alexa wants the answer like WHEP returns it.
                    return "\r\n".join(_lines(answer)) + "\r\n"
                gather_end = min(budget_end, last + gather_ms / 1000)
            elif kind == "candidate":
                cand = _candidate_fields(data.get("candidate"))
                if cand[0] == "":
                    if answer is not None:
                        break  # end of candidates
                else:
                    cands.append(cand)
        return insert_candidates(answer, cands)
    except BaseException:
        if not task.done():
            task.cancel()
        close_session(camera, session_id)
        raise


def close_session(camera: Any, session_id: str) -> None:
    """camera/entity.py:506 `close_webrtc_session` (callback, ignores unknown ids); never raises."""
    try:
        camera.close_webrtc_session(session_id)
    except Exception:  # noqa: BLE001
        pass


def new_session_id() -> str:
    return uuid.uuid4().hex


Sessions = dict[str, tuple[str, float]]  # session_id -> (camera entity_id, time.monotonic() at start)


def close_by_id(sessions: Sessions, lookup: Callable[[str], Any | None], session_id: str) -> bool:
    """Close a tracked session; unknown ids are ignored. `lookup(entity_id)` returns the camera or None."""
    entry = sessions.pop(session_id, None)
    if entry is None:
        return False
    camera = lookup(entry[0])
    if camera is not None:
        close_session(camera, session_id)
    return True


def close_all(sessions: Sessions, lookup: Callable[[str], Any | None]) -> None:
    for session_id in list(sessions):
        close_by_id(sessions, lookup, session_id)


def sweep(sessions: Sessions, lookup: Callable[[str], Any | None], now: float, ttl: float = SESSION_TTL_S) -> list[str]:
    """Close sessions older than `ttl` (the bridge forgot them); returns their ids."""
    old = [sid for sid, (_, started) in sessions.items() if now - started >= ttl]
    for sid in old:
        close_by_id(sessions, lookup, sid)
    return old
