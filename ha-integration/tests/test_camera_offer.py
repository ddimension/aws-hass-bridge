"""camera_offer.py (pure logic, fake camera): python3 -m unittest."""

import asyncio
import importlib.util
import pathlib
import sys
import time
import types
import unittest

_DIR = pathlib.Path(__file__).parent.parent / "custom_components"
_PKG = types.ModuleType("aws_hass_bridge")
_PKG.__path__ = [str(_DIR / "aws_hass_bridge")]
sys.modules.setdefault("aws_hass_bridge", _PKG)
_SPEC = importlib.util.spec_from_file_location(
    "aws_hass_bridge.camera_offer", _DIR / "aws_hass_bridge" / "camera_offer.py"
)
c = importlib.util.module_from_spec(_SPEC)
sys.modules["aws_hass_bridge.camera_offer"] = c
_SPEC.loader.exec_module(c)  # type: ignore[union-attr]

ANSWER = "v=0\r\no=- 1 1 IN IP4 0.0.0.0\r\ns=-\r\nt=0 0\r\nm=video 9 UDP/TLS/RTP/SAVPF 96\r\na=mid:0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=mid:1\r\n"


class Msg:
    def __init__(self, data):
        self.data = data

    def as_dict(self):
        return self.data


def answer(sdp=ANSWER):
    return Msg({"type": "answer", "answer": sdp})


def cand(text, index=None, mid=None):
    d = {"candidate": text}
    if index is not None:
        d["sdpMLineIndex"] = index
    if mid is not None:
        d["sdpMid"] = mid
    return Msg({"type": "candidate", "candidate": d})


class FakeCamera:
    """Plays `script`: a list of (delay_s, message) after the offer; or raises `error`."""

    def __init__(self, script=(), error=None):
        self.script = script
        self.error = error
        self.closed = []
        self.offers = []

    async def async_handle_async_webrtc_offer(self, offer, session_id, send_message):
        self.offers.append((offer, session_id))
        if self.error:
            raise self.error
        for delay, message in self.script:
            await asyncio.sleep(delay)
            send_message(message)

    def close_webrtc_session(self, session_id):
        self.closed.append(session_id)


class Insert(unittest.TestCase):
    def test_sections_and_end(self):
        out = c.insert_candidates(
            ANSWER,
            [("candidate:1 1 udp 1 192.0.2.1 5000 typ host", 0, None), ("a=candidate:2 1 udp 1 192.0.2.2 5001 typ host", None, "1")],
        )
        self.assertTrue(out.endswith("\r\n"))
        self.assertNotIn("\n", out.replace("\r\n", ""))
        v, a = out.split("m=audio")
        self.assertIn("a=candidate:1 1 udp 1 192.0.2.1 5000 typ host\r\n", v)
        self.assertNotIn("192.0.2.2", v)
        self.assertIn("a=candidate:2 1 udp 1 192.0.2.2 5001 typ host\r\n", a)
        self.assertNotIn("a=end-of-candidates", out)

    def test_no_index_goes_to_first_and_dups_skipped(self):
        x = ("candidate:1 1 udp 1 192.0.2.1 5000 typ host", None, None)
        out = c.insert_candidates(ANSWER, [x, x, ("", None, None), ("junk", 0, None)])
        self.assertEqual(out.count("192.0.2.1"), 1)
        self.assertLess(out.index("192.0.2.1"), out.index("m=audio"))
        again = c.insert_candidates(out, [x])  # idempotent
        self.assertEqual(again.count("192.0.2.1"), 1)
        self.assertEqual(again, out)

    def test_no_media(self):
        with self.assertRaises(c.CameraOfferError):
            c.insert_candidates("v=0\r\n", [])


class Negotiate(unittest.TestCase):
    def run_neg(self, camera, gather_ms=100):
        return asyncio.run(c.negotiate(camera, "OFFER", "sid", gather_ms))

    def test_answer_with_inline_candidates_is_returned_unchanged(self):
        inline = ANSWER.replace("a=mid:0\r\n", "a=mid:0\r\na=candidate:9 1 udp 1 192.0.2.9 8555 typ host\r\n")
        cam = FakeCamera([(0.0, answer(inline)), (0.01, cand("candidate:9 1 udp 2 192.0.2.9 8555 typ host ufrag x generation 0"))])
        out = asyncio.run(c.negotiate(cam, "offer", "s1", 1500))
        self.assertEqual(out, inline)

    def test_answer_plus_trickled(self):
        cam = FakeCamera(
            [
                (0.0, answer()),
                (0.01, cand("candidate:1 1 udp 1 192.0.2.1 5000 typ host", 0)),
                (0.01, cand("candidate:2 1 udp 1 192.0.2.2 5001 typ host", 1)),
                (1.0, cand("candidate:3 1 udp 1 192.0.2.3 5002 typ host", 0)),  # after the window
            ]
        )
        out = self.run_neg(cam)
        self.assertEqual(cam.offers, [("OFFER", "sid")])
        v, a = out.split("m=audio")
        self.assertIn("192.0.2.1", v)
        self.assertIn("192.0.2.2", a)
        self.assertNotIn("192.0.2.3", out)
        self.assertEqual(cam.closed, [])

    def test_candidates_before_answer_and_end_marker(self):
        cam = FakeCamera(
            [(0.0, cand("candidate:1 1 udp 1 192.0.2.1 5000 typ host", 0)), (0.0, answer()), (0.0, cand("")), (0.5, cand("candidate:9 1 udp 1 192.0.2.9 1 typ host"))]
        )
        out = asyncio.run(c.negotiate(cam, "O", "s", 3000))  # returns early on the end marker
        self.assertIn("192.0.2.1", out)
        self.assertNotIn("192.0.2.9", out)

    def test_budget_without_answer_closes_session(self):
        cam = FakeCamera([(5.0, answer())])
        with self.assertRaises(c.CameraOfferError) as cm:
            asyncio.run(c.negotiate(cam, "O", "sid", 100, budget_ms=150))
        self.assertEqual(str(cm.exception), c.MSG_FAILED)
        self.assertEqual(cam.closed, ["sid"])

    def test_late_answer_leaves_little_gather_time(self):
        cam = FakeCamera([(0.25, answer()), (0.0, cand("candidate:1 1 udp 1 192.0.2.1 5000 typ host", 0)), (0.2, cand("candidate:2 1 udp 1 192.0.2.2 5000 typ host", 0))])
        start = time.monotonic()
        out = asyncio.run(c.negotiate(cam, "O", "sid", 1500, budget_ms=300, idle_ms=300))
        self.assertLess(time.monotonic() - start, 0.45)  # never beyond the budget
        self.assertIn("192.0.2.1", out)
        self.assertNotIn("192.0.2.2", out)

    def test_idle_ends_gathering(self):
        cam = FakeCamera([(0.0, answer()), (0.0, cand("candidate:1 1 udp 1 192.0.2.1 5000 typ host", 0)), (1.0, cand("candidate:2 1 udp 1 192.0.2.2 5000 typ host", 0))])
        start = time.monotonic()
        out = asyncio.run(c.negotiate(cam, "O", "sid", 3000, budget_ms=3000, idle_ms=100))
        self.assertLess(time.monotonic() - start, 0.6)
        self.assertNotIn("192.0.2.2", out)

    def test_error_after_answer_keeps_answer(self):
        cam = FakeCamera([(0.0, answer()), (0.0, Msg({"type": "error", "code": "x", "message": "boom"}))])
        out = self.run_neg(cam)
        self.assertIn("m=video", out)
        self.assertEqual(cam.closed, [])

    def test_error_message(self):
        cam = FakeCamera([(0.0, Msg({"type": "error", "code": "x", "message": "boom"}))])
        with self.assertRaises(c.CameraOfferError) as cm:
            self.run_neg(cam)
        self.assertEqual(str(cm.exception), c.MSG_WEBRTC)  # fixed text, never the provider's
        self.assertEqual(cam.closed, ["sid"])

    def test_offer_raises(self):
        cam = FakeCamera(error=RuntimeError("rtsp://user:secret@192.0.2.1/x"))
        with self.assertRaises(c.CameraOfferError) as cm:
            self.run_neg(cam)
        self.assertEqual(str(cm.exception), c.MSG_FAILED)
        self.assertNotIn("secret", str(cm.exception))
        self.assertEqual(cam.closed, ["sid"])


class Close(unittest.TestCase):
    def test_close_and_unknown(self):
        cam = FakeCamera()
        sessions = {"a": ("camera.x", 0.0), "b": ("camera.gone", 0.0)}
        look = {"camera.x": cam}.get
        self.assertTrue(c.close_by_id(sessions, look, "a"))
        self.assertFalse(c.close_by_id(sessions, look, "nope"))
        self.assertEqual(cam.closed, ["a"])
        c.close_all(sessions, look)  # camera.gone vanished: no error
        self.assertEqual(sessions, {})

    def test_sweep_old_sessions(self):
        cam = FakeCamera()
        sessions = {"old": ("camera.x", 0.0), "new": ("camera.x", 5000.0)}
        self.assertEqual(c.sweep(sessions, {"camera.x": cam}.get, now=4000.0), ["old"])
        self.assertEqual(cam.closed, ["old"])
        self.assertEqual(list(sessions), ["new"])

    def test_budget_clamp(self):
        self.assertEqual(c.clamp_budget_ms(99999), 3500)
        self.assertEqual(c.clamp_budget_ms(None), 2700)

    def test_gather_clamp(self):
        self.assertEqual(c.clamp_gather_ms(99999), 3000)
        self.assertEqual(c.clamp_gather_ms(-5), 0)
        self.assertEqual(c.clamp_gather_ms("x"), 1500)


if __name__ == "__main__":
    unittest.main()
