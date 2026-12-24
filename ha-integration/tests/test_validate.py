"""Pure-Python tests for validate.py: python3 -m unittest."""

import copy
import importlib.util
import pathlib
import sys
import types
import unittest

_DIR = pathlib.Path(__file__).parent.parent / "custom_components" / "aws_hass_bridge"
# placeholders() imports accounts.py lazily: load as a package without importing __init__.py
_PKG = sys.modules.get("aws_hass_bridge")
if _PKG is None:
    _PKG = types.ModuleType("aws_hass_bridge")
    _PKG.__path__ = [str(_DIR)]
    sys.modules["aws_hass_bridge"] = _PKG
_SPEC = importlib.util.spec_from_file_location("aws_hass_bridge.validate", _DIR / "validate.py")
v = importlib.util.module_from_spec(_SPEC)
sys.modules["aws_hass_bridge.validate"] = v
_SPEC.loader.exec_module(v)  # type: ignore[union-attr]


def text_name(text, locale="de-DE"):
    return {"@type": "text", "value": {"text": text, "locale": locale}}


def rng(instance, name, lo=0, hi=100, step=1):
    return {"type": "AlexaInterface", "interface": "Alexa.RangeController", "version": "3", "instance": instance,
            "capabilityResources": {"friendlyNames": [text_name(name)]},
            "properties": {"supported": [{"name": "rangeValue"}], "retrievable": True},
            "configuration": {"supportedRange": {"minimumValue": lo, "maximumValue": hi, "precision": step}}}


def toggle(instance, name):
    return {"type": "AlexaInterface", "interface": "Alexa.ToggleController", "version": "3", "instance": instance,
            "capabilityResources": {"friendlyNames": [text_name(name)]},
            "properties": {"supported": [{"name": "toggleState"}], "retrievable": True}}


def endpoint(**kw):
    ep = {"endpointId": "light#flood", "manufacturerName": "Home Assistant", "friendlyName": "Flutlicht",
          "description": "Licht via Home Assistant", "displayCategories": ["LIGHT"],
          "cookie": {"ahb_device": "abc", "ahb_merged": "sensor.p"},
          "capabilities": [
              {"type": "AlexaInterface", "interface": "Alexa.PowerController", "version": "3",
               "properties": {"supported": [{"name": "powerState"}], "retrievable": True}},
              rng("sensor.p|value", "Leistung in W"),
              toggle("switch.boost|power", "Boost"),
              {"type": "AlexaInterface", "interface": "Alexa", "version": "3"}]}
    ep.update(kw)
    return ep


def discover(*eps):
    return {"event": {"header": {"namespace": "Alexa.Discovery", "name": "Discover.Response", "payloadVersion": "3"},
                      "payload": {"endpoints": list(eps)}}}


def run(*eps):
    resp, problems = v.validate_discovery(discover(*eps))
    return resp["event"]["payload"]["endpoints"], problems


class ValidateTests(unittest.TestCase):
    def test_valid_endpoint_unchanged(self):
        resp = discover(endpoint(), endpoint(endpointId="switch#b", displayCategories=["SWITCH"]))
        orig = copy.deepcopy(resp)
        out, problems = v.validate_discovery(resp)
        self.assertEqual(out, orig)
        self.assertEqual(resp, orig)  # input not mutated
        self.assertEqual(problems, [])

    def test_duplicate_text_names_renamed(self):
        ep = endpoint()
        ep["capabilities"] += [toggle("switch.a|power", "Boost"), toggle("switch.b|power", "boost")]
        eps, problems = run(ep)
        names = [c["capabilityResources"]["friendlyNames"][0]["value"]["text"]
                 for c in eps[0]["capabilities"] if c.get("instance")]
        self.assertEqual(names, ["Leistung in W", "Boost", "Boost 2", "boost 3"])
        self.assertEqual([p["action"] for p in problems], ["repaired", "repaired"])
        self.assertEqual(problems[0]["endpoint_id"], "light#flood")
        self.assertEqual(problems[0]["friendly_name"], "Flutlicht")
        self.assertIn("'Boost' -> 'Boost 2'", problems[0]["detail"])

    def test_same_name_other_locale_is_fine(self):
        ep = endpoint()
        ep["capabilities"].append(toggle("switch.a|power", "Boost"))
        ep["capabilities"][-1]["capabilityResources"]["friendlyNames"][0]["value"]["locale"] = "en-US"
        self.assertEqual(run(ep)[1], [])

    def test_duplicate_asset_name_dropped(self):
        asset = {"@type": "asset", "value": {"assetId": "Alexa.Setting.Preset"}}
        a, b = toggle("switch.a|power", "x"), toggle("switch.b|power", "y")
        a["capabilityResources"]["friendlyNames"] = [asset]
        b["capabilityResources"]["friendlyNames"] = [copy.deepcopy(asset)]
        ep = endpoint()
        ep["capabilities"] += [a, b]
        eps, problems = run(ep)
        instances = [c.get("instance") for c in eps[0]["capabilities"]]
        self.assertIn("switch.a|power", instances)
        self.assertNotIn("switch.b|power", instances)
        self.assertEqual(problems[-1]["action"], "dropped")

    def test_duplicate_instance_dropped(self):
        ep = endpoint()
        ep["capabilities"].append(toggle("switch.boost|power", "Anders"))
        eps, problems = run(ep)
        self.assertEqual(len(eps[0]["capabilities"]), 4)
        self.assertEqual(len(problems), 1)
        self.assertEqual(problems[0]["action"], "dropped")
        self.assertIn("duplicate capability Alexa.ToggleController/switch.boost|power", problems[0]["detail"])

    def test_invalid_endpoint_id_dropped(self):
        long_id = "light#" + "a" * 260
        eps, problems = run(endpoint(endpointId="light#ä"), endpoint(endpointId=long_id), endpoint())
        self.assertEqual([e["endpointId"] for e in eps], ["light#flood"])
        self.assertEqual([p["action"] for p in problems], ["dropped", "dropped"])

    def test_duplicate_endpoint_id_dropped(self):
        eps, problems = run(endpoint(), endpoint())
        self.assertEqual(len(eps), 1)
        self.assertEqual(problems[0]["detail"], "duplicate endpointId")

    def test_long_and_empty_names(self):
        eps, problems = run(endpoint(friendlyName="x" * 300, description="d" * 300, manufacturerName=""),
                            endpoint(endpointId="light#kinder_zimmer", friendlyName="  \x01 "))
        self.assertEqual(len(eps[0]["friendlyName"]), 256)  # friendlyName limit is 256
        self.assertEqual(len(eps[0]["description"]), 128)
        self.assertEqual(eps[0]["manufacturerName"], "Home Assistant")
        self.assertEqual(eps[1]["friendlyName"], "kinder zimmer")
        self.assertEqual(len(problems), 4)

    def test_control_chars_stripped(self):
        eps, _ = run(endpoint(friendlyName="Licht\n\x00oben"))
        self.assertEqual(eps[0]["friendlyName"], "Lichtoben")

    def test_empty_categories_become_other(self):
        for cats in ([], None, ["NOPE"]):
            eps, problems = run(endpoint(displayCategories=cats))
            self.assertEqual(eps[0]["displayCategories"], ["OTHER"])
            self.assertEqual(len(problems), 1)
        eps, problems = run(endpoint(displayCategories=["CAMERA", "NOPE"]))
        self.assertEqual(eps[0]["displayCategories"], ["CAMERA", "NOPE"])  # kept, only reported
        self.assertEqual(problems[0]["action"], "reported")

    def test_invalid_range_dropped(self):
        for args in ((10, 10, 1), (5, 1, 1), (0, 100, 0), (0, 100, -1), (0, "x", 1)):
            ep = endpoint()
            ep["capabilities"].append(rng("sensor.q|value", "Q", *args))
            eps, problems = run(ep)
            self.assertEqual(len(eps[0]["capabilities"]), 4, args)
            self.assertEqual(problems[0]["action"], "dropped")
            self.assertIn("supportedRange", problems[0]["detail"])

    def test_range_without_configuration_dropped(self):
        ep = endpoint()
        del ep["capabilities"][1]["configuration"]
        self.assertEqual(len(run(ep)[0][0]["capabilities"]), 3)

    def test_alexa_interface_added(self):
        ep = endpoint()
        ep["capabilities"] = [c for c in ep["capabilities"] if c["interface"] != "Alexa"]
        eps, problems = run(ep)
        self.assertEqual(eps[0]["capabilities"][0]["interface"], "Alexa")
        self.assertEqual(problems[0]["action"], "repaired")

    def test_too_many_capabilities(self):
        ep = endpoint()
        ep["capabilities"] += [toggle(f"switch.s{i}|power", f"S{i}") for i in range(110)]
        eps, problems = run(ep)
        self.assertEqual(len(eps[0]["capabilities"]), 100)
        self.assertEqual(problems[0]["action"], "dropped")

    def test_cookie(self):
        eps, problems = run(endpoint(cookie={"a": 1}))
        self.assertEqual(eps[0]["cookie"], {"a": "1"})
        self.assertEqual(problems[0]["action"], "repaired")
        eps, problems = run(endpoint(cookie={"ahb_merged": "x" * 6000}))
        self.assertEqual(len(eps[0]["cookie"]["ahb_merged"]), 6000)  # kept
        self.assertEqual(problems[0]["action"], "reported")
        eps, _ = run(endpoint(cookie="oops"))
        self.assertNotIn("cookie", eps[0])

    def test_non_discover_untouched(self):
        for x in (None, [], {"event": {"header": {"name": "StateReport"}}}, {"event": {"header": {"name": "Discover.Response"}, "payload": None}}):
            self.assertEqual(v.validate_discovery(x), (x, []))

    def test_placeholders(self):
        problems = [{"endpoint_id": f"light#a_{i}", "friendly_name": "Licht [x]", "action": "repaired", "detail": "d_*"} for i in range(12)]
        ph = v.placeholders(problems)
        self.assertEqual(ph["count"], "12")
        lines = ph["list"].split("\n")
        self.assertEqual(len(lines), 11)
        self.assertEqual(lines[0], "- Licht x (`light#a_0`): d")
        self.assertEqual(lines[-1], "- ... +2")


if __name__ == "__main__":
    unittest.main()
