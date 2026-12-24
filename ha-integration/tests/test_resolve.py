"""Pure-Python tests for resolve.py (no Home Assistant needed): python3 -m unittest."""

import importlib.util
import pathlib
import unittest

_PATH = (
    pathlib.Path(__file__).parent.parent / "custom_components" / "aws_hass_bridge" / "resolve.py"
)
_SPEC = importlib.util.spec_from_file_location("ahb_resolve", _PATH)
r = importlib.util.module_from_spec(_SPEC)
_SPEC.loader.exec_module(r)  # type: ignore[union-attr]


class Computed:  # stands in for HA's COMPUTED_NAME singleton (not a str)
    pass


class ParseTests(unittest.TestCase):
    def test_defaults_roundtrip(self):
        text = r.format_category_labels(r.DEFAULT_CATEGORY_LABELS)
        self.assertEqual(r.parse_category_labels(text), r.DEFAULT_CATEGORY_LABELS)

    def test_whitespace_case_newlines_order(self):
        got = r.parse_category_labels(" Alexa Licht = light ,\nB=switch,, ")
        self.assertEqual(list(got.items()), [("Alexa Licht", "LIGHT"), ("B", "SWITCH")])

    def test_empty_is_fine(self):
        self.assertEqual(r.parse_category_labels(" , "), {})

    def test_errors(self):
        for text, code in [
            ("Alexa Licht", "invalid_category_format"),
            ("=LIGHT", "invalid_category_format"),
            ("A=", "invalid_category_format"),
            ("A=NOPE", "invalid_category"),
            ("A=LIGHT, A=SWITCH", "duplicate_label"),
        ]:
            with self.assertRaises(r.CategoryParseError, msg=text) as cm:
                r.parse_category_labels(text)
            self.assertEqual(cm.exception.code, code)

    def test_label_with_equals_sign(self):
        self.assertEqual(r.parse_category_labels("a=b=LIGHT"), {"a=b": "LIGHT"})


class ConfTests(unittest.TestCase):
    cats = r.DEFAULT_CATEGORY_LABELS

    def conf(self, eid, aliases=(), labels=()):
        return r.build_entity_conf(eid, list(aliases), set(labels), self.cats)

    def test_name_from_first_alias_stripped(self):
        self.assertEqual(self.conf("light.a", ["  Deckenlampe ", "x"]), {"name": "Deckenlampe"})

    def test_computed_or_blank_first_alias_gives_no_name(self):
        self.assertEqual(self.conf("light.a", [Computed(), "x"]), {})
        self.assertEqual(self.conf("light.a", ["  "]), {})
        self.assertEqual(self.conf("light.a"), {})

    def test_category_first_matching_in_config_order(self):
        self.assertEqual(
            self.conf("switch.a", labels=["Alexa Schalter", "Alexa Licht"]),
            {"display_categories": "LIGHT"},
        )

    def test_automation_defaults_to_switch_but_label_wins(self):
        self.assertEqual(self.conf("automation.x"), {"display_categories": "SWITCH"})
        self.assertEqual(
            self.conf("automation.x", labels=["Alexa Lautsprecher"]),
            {"display_categories": "SPEAKER"},
        )

    def test_other_domains_without_label_have_none(self):
        self.assertEqual(self.conf("cover.a"), {})


class ExposeTests(unittest.TestCase):
    def test_label_required(self):
        self.assertTrue(r.is_exposed("light.a", {"Alexa Skill"}, "Alexa Skill"))
        self.assertFalse(r.is_exposed("light.a", {"Other"}, "Alexa Skill"))
        self.assertFalse(r.is_exposed("light.a", set(), "Alexa Skill"))

    def test_never_blocks_only_climate(self):
        labels = {"Alexa Skill", r.NEVER_LABEL}
        self.assertFalse(r.is_exposed("climate.boiler", labels, "Alexa Skill"))
        self.assertTrue(r.is_exposed("light.a", labels, "Alexa Skill"))

    def test_valid_categories(self):
        self.assertIn("ACTIVITY_TRIGGER", r.VALID_CATEGORIES)
        self.assertEqual(len(r.VALID_CATEGORIES), 49)
        for c in r.DEFAULT_CATEGORY_LABELS.values():
            self.assertIn(c, r.VALID_CATEGORIES)



class ExposeDecisionTests(unittest.TestCase):
    def d(self, eid, mode, exposed=(), excluded=(), labels=(), **kw):
        return r.expose_decision(eid, mode, set(exposed), set(excluded), set(labels), **kw)

    def test_selected_only_listed(self):
        self.assertTrue(self.d("light.a", "selected", exposed={"light.a"}))
        self.assertFalse(self.d("light.b", "selected", exposed={"light.a"}))
        # an explicit choice wins over hidden/disabled flags
        self.assertTrue(self.d("light.a", "selected", exposed={"light.a"}, hidden=True))

    def test_excluded_wins_in_both_modes(self):
        self.assertFalse(self.d("light.a", "selected", exposed={"light.a"}, excluded={"light.a"}))
        self.assertFalse(self.d("light.a", "all", excluded={"light.a"}))

    def test_all_skips_hidden_disabled_categories(self):
        self.assertTrue(self.d("light.a", "all"))
        self.assertFalse(self.d("light.a", "all", hidden=True))
        self.assertFalse(self.d("light.a", "all", disabled=True))
        self.assertFalse(self.d("sensor.a", "all", category="diagnostic"))
        self.assertFalse(self.d("sensor.a", "all", category="config"))

    def test_never_label_on_climate(self):
        self.assertFalse(self.d("climate.a", "all", labels={r.NEVER_LABEL}))
        self.assertFalse(self.d("climate.a", "selected", exposed={"climate.a"}, labels={r.NEVER_LABEL}))
        self.assertTrue(self.d("light.a", "all", labels={r.NEVER_LABEL}))


class MigrateOptionsTests(unittest.TestCase):
    def test_label_becomes_selected_list(self):
        old = {"label": "Alexa Skill", "locale": "de-DE"}
        new = r.migrate_options(old, ["light.b", "light.a", "light.a"])
        self.assertEqual(new["expose_mode"], "selected")
        self.assertEqual(new["exposed_entities"], ["light.a", "light.b"])
        self.assertEqual(new["excluded_entities"], [])
        self.assertEqual(new["label"], "Alexa Skill")
        self.assertEqual(new["locale"], "de-DE")
        self.assertNotIn("expose_mode", old)

    def test_already_migrated_unchanged(self):
        opts = {"expose_mode": "all", "exposed_entities": ["x.y"]}
        self.assertEqual(r.migrate_options(opts, ["light.a"]), opts)


if __name__ == "__main__":
    unittest.main()
