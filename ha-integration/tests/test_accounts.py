"""Pure-Python tests for the account logic in accounts.py: python3 -m unittest."""

import importlib.util
import pathlib
import sys
import types
import unittest

_DIR = pathlib.Path(__file__).parent.parent / "custom_components"
# accounts.py uses relative imports (const.py): load it as a package without importing __init__.py
_PKG = types.ModuleType("aws_hass_bridge")
_PKG.__path__ = [str(_DIR / "aws_hass_bridge")]
sys.modules["aws_hass_bridge"] = _PKG
_SPEC = importlib.util.spec_from_file_location(
    "aws_hass_bridge.accounts", _DIR / "aws_hass_bridge" / "accounts.py"
)
a = importlib.util.module_from_spec(_SPEC)
sys.modules["aws_hass_bridge.accounts"] = a
_SPEC.loader.exec_module(a)  # type: ignore[union-attr]


class UpsertTest(unittest.TestCase):
    def test_new_is_pending(self):
        r = a.upsert_pending({}, "acct-1", "Bob", "b@x", 10.0)
        self.assertEqual(
            r["acct-1"],
            {"name": "Bob", "email": "b@x", "first_seen": 10.0, "status": "pending", "user_id": None, "label_ids": None},
        )

    def test_existing_keeps_status_and_first_seen(self):
        d = a.assign(a.upsert_pending({}, "acct-1", "B", None, 1.0), "acct-1", "u1", ["Alexa Skill"])
        r = a.upsert_pending(d, "acct-1", "Bob", "b@x", 99.0)
        e = r["acct-1"]
        self.assertEqual((e["status"], e["user_id"], e["first_seen"]), ("assigned", "u1", 1.0))
        self.assertEqual((e["name"], e["email"]), ("Bob", "b@x"))

    def test_missing_name_keeps_old(self):
        d = a.upsert_pending({}, "c", "Bob", "b@x", 1.0)
        e = a.upsert_pending(d, "c", None, None, 2.0)["c"]
        self.assertEqual((e["name"], e["email"]), ("Bob", "b@x"))

    def test_input_not_mutated(self):
        d = a.upsert_pending({}, "c", "n", None, 1.0)
        a.upsert_pending(d, "c", "m", None, 2.0)
        self.assertEqual(d["c"]["name"], "n")


class AssignTest(unittest.TestCase):
    def setUp(self):
        self.d = a.upsert_pending({}, "c", "Bob", None, 1.0)

    def test_assign_and_view(self):
        d = a.assign(self.d, "c", "u1", None)
        self.assertEqual(a.assigned_view(d), {"c": {"user_id": "u1", "label_ids": None, "name": "Bob"}})

    def test_pending_not_in_view(self):
        self.assertEqual(a.assigned_view(self.d), {})

    def test_labels_normalized(self):
        d = a.assign(self.d, "c", "u1", ["A", " A ", "", "B"])
        self.assertEqual(d["c"]["label_ids"], ["A", "B"])
        self.assertIsNone(a.assign(self.d, "c", "u1", [])["c"]["label_ids"])

    def test_revoke(self):
        d = a.revoke(a.assign(self.d, "c", "u1", ["A"]), "c")
        self.assertEqual((d["c"]["status"], d["c"]["user_id"], d["c"]["label_ids"]), ("pending", None, ["A"]))  # labels kept
        self.assertEqual(a.assigned_view(d), {})

    def test_errors(self):
        with self.assertRaises(KeyError):
            a.assign(self.d, "x", "u", None)
        with self.assertRaises(KeyError):
            a.revoke(self.d, "x")
        with self.assertRaises(ValueError):
            a.assign(self.d, "c", "", None)


class LabelsTest(unittest.TestCase):
    def test_resolve_none_vs_empty(self):
        names = {"l1": "Alexa Skill", "l2": "Other"}
        self.assertIsNone(a.resolve_labels(None, names))
        self.assertIsNone(a.resolve_labels([], names))
        self.assertEqual(a.resolve_labels(["l2", "l1"], names), ["Other", "Alexa Skill"])
        self.assertEqual(a.resolve_labels(["l1", "gone"], names), ["Alexa Skill"])
        self.assertEqual(a.resolve_labels(["gone"], names), [])  # never None: nothing, not everything

    def test_migrate_names_to_ids(self):
        old = {
            "a": {"status": "assigned", "user_id": "u", "labels": ["Alexa Skill", "Deleted"]},
            "b": {"status": "assigned", "user_id": "u", "labels": None},
            "c": {"status": "pending", "user_id": None, "label_ids": None},
        }
        new, changed = a.migrate_labels(old, {"Alexa Skill": "l1"})
        self.assertTrue(changed)
        self.assertEqual(new["a"]["label_ids"], ["l1", "Deleted"])  # unresolved stays: restrictive
        self.assertNotIn("labels", new["a"])
        self.assertIsNone(new["b"]["label_ids"])
        self.assertEqual(a.resolve_labels(new["a"]["label_ids"], {"l1": "Alexa Skill"}), ["Alexa Skill"])
        self.assertEqual(a.migrate_labels(new, {})[1], False)
        self.assertIn("labels", old["a"])

    def test_revoke_user_and_forget(self):
        d = a.upsert_pending({}, "x", "X", None, 1.0)
        d = a.assign(a.upsert_pending(d, "y", "Y", None, 1.0), "y", "u1", ["l1"])
        d = a.assign(d, "x", "u2", None)
        r, callers = a.revoke_user(d, "u1")
        self.assertEqual(callers, ["y"])
        self.assertEqual((r["y"]["status"], r["y"]["user_id"], r["y"]["label_ids"]), ("pending", None, ["l1"]))  # labels kept
        self.assertEqual(r["x"]["status"], "assigned")
        self.assertEqual(list(a.forget(d, "x")), ["y"])
        with self.assertRaises(KeyError):
            a.forget(d, "zz")


class CleanTextTest(unittest.TestCase):
    def test_clean(self):
        self.assertEqual(a.clean_text("  Max [x](http://e) *b* `c`\n#h | <i>!\\ "), "Max xhttp://e b c h i")
        self.assertEqual(a.clean_text("a\r\n\n  b\tc"), "a b c")
        self.assertEqual(a.clean_text("x" * 100), "x" * 64)
        self.assertIsNone(a.clean_text("[]()"))
        self.assertIsNone(a.clean_text(None))
        self.assertIsNone(a.clean_text(5))

    def test_parse_cleans(self):
        self.assertEqual(a.parse_account({"caller": "c", "name": "[N](u)", "email": "a_b@x"}), ("c", "[N](u)", "a_b@x"))


class ParseTest(unittest.TestCase):
    def test_parse(self):
        self.assertEqual(a.parse_account({"caller": " c ", "name": "N", "email": ""}), ("c", "N", None))
        for bad in (None, {}, {"caller": ""}, {"caller": 5}):
            with self.assertRaises(ValueError):
                a.parse_account(bad)

    def test_display_name(self):
        self.assertEqual(a.display_name("c", {}), ("c", "?"))
        self.assertEqual(a.display_name("c", {"name": "N", "email": "e"}), ("N", "e"))


if __name__ == "__main__":
    unittest.main()
