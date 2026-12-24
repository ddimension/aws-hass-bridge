"""Pure-Python tests for adjust.py: python3 -m unittest."""

import importlib.util
import pathlib
import unittest

_PATH = (
    pathlib.Path(__file__).parent.parent / "custom_components" / "aws_hass_bridge" / "adjust.py"
)
_SPEC = importlib.util.spec_from_file_location("ahb_adjust", _PATH)
a = importlib.util.module_from_spec(_SPEC)
_SPEC.loader.exec_module(a)  # type: ignore[union-attr]


def cap(i):
    return {"type": "AlexaInterface", "interface": i, "version": "3"}


class StripTests(unittest.TestCase):
    def test_discover_strips_power_only_for_thermostats(self):
        r = {"event": {"header": {"name": "Discover.Response"}, "payload": {"endpoints": [
            {"endpointId": "climate#a", "displayCategories": ["THERMOSTAT"],
             "capabilities": [cap("Alexa.PowerController"), cap("Alexa.ThermostatController")]},
            {"endpointId": "switch#b", "displayCategories": ["SWITCH"],
             "capabilities": [cap("Alexa.PowerController")]},
        ]}}}
        eps = a.strip_thermostat_power(r)["event"]["payload"]["endpoints"]
        self.assertEqual([c["interface"] for c in eps[0]["capabilities"]], ["Alexa.ThermostatController"])
        self.assertEqual([c["interface"] for c in eps[1]["capabilities"]], ["Alexa.PowerController"])

    def test_state_report_strips_power_state_for_climate(self):
        r = {"event": {"header": {"name": "StateReport"}, "endpoint": {"endpointId": "climate#a"}},
             "context": {"properties": [
                 {"namespace": "Alexa.PowerController", "name": "powerState"},
                 {"namespace": "Alexa.ThermostatController", "name": "thermostatMode"}]}}
        props = a.strip_thermostat_power(r)["context"]["properties"]
        self.assertEqual([p["name"] for p in props], ["thermostatMode"])

    def test_other_endpoints_untouched(self):
        r = {"event": {"endpoint": {"endpointId": "switch#b"}},
             "context": {"properties": [{"namespace": "Alexa.PowerController", "name": "powerState"}]}}
        self.assertEqual(len(a.strip_thermostat_power(r)["context"]["properties"]), 1)

    def test_garbage_passes(self):
        for x in (None, [], {"event": None}, {"event": {"payload": None}}):
            self.assertEqual(a.strip_thermostat_power(x), x)


class OverrideTests(unittest.TestCase):
    def test_capability_patch_remove_add(self):
        r = {"event": {"payload": {"endpoints": [{"endpointId": "climate#t", "capabilities": [
            cap("Alexa.ThermostatController"), cap("Alexa.TemperatureSensor")]}]}}}
        o = {"climate#t": {"capabilities": {"Alexa.ThermostatController": {"version": "3.2"},
                                             "Alexa.TemperatureSensor": None, "Alexa.X": {"a": 1}}}}
        caps = a.apply_overrides(r, o)["event"]["payload"]["endpoints"][0]["capabilities"]
        self.assertEqual([(c["interface"], c["version"]) for c in caps], [("Alexa.ThermostatController", "3.2"), ("Alexa.X", "3")])

    def test_property_patch(self):
        r = {"event": {"endpoint": {"endpointId": "climate#t"}}, "context": {"properties": [
            {"namespace": "Alexa.ThermostatController", "name": "thermostatMode", "value": "AUTO", "timeOfSample": "T", "uncertaintyInMilliseconds": 0},
            {"namespace": "Alexa.ThermostatController", "name": "targetSetpoint", "value": 1}]}}
        o = {"climate#t": {"properties": {"thermostatMode": "ECO", "targetSetpoint": None, "lowerSetpoint": {"value": 5}}}}
        props = a.apply_overrides(r, o)["context"]["properties"]
        self.assertEqual([(p["name"], p["value"]) for p in props], [("thermostatMode", "ECO"), ("lowerSetpoint", {"value": 5})])
        self.assertEqual(props[1]["timeOfSample"], "T")

    def test_no_overrides(self):
        r = {"event": {"endpoint": {"endpointId": "climate#t"}}, "context": {"properties": []}}
        self.assertIs(a.apply_overrides(r, None), r)
class DualTests(unittest.TestCase):
    def rep(self, mode):
        t = {"namespace": "Alexa.ThermostatController", "name": "targetSetpoint",
             "value": {"value": 18.5, "scale": "CELSIUS"}}
        return {"event": {"endpoint": {"endpointId": "climate#trv"}}, "context": {"properties": [
            {"namespace": "Alexa.ThermostatController", "name": "thermostatMode", "value": mode}, t]}}

    def test_auto_reports_equal_lower_upper(self):
        props = a.report_auto_dual(self.rep("AUTO"), lambda e: True)["context"]["properties"]
        self.assertEqual(sorted(p["name"] for p in props), ["lowerSetpoint", "thermostatMode", "upperSetpoint"])
        self.assertTrue(all(p["value"]["value"] == 18.5 for p in props if "Setpoint" in p["name"]))

    def test_heat_keeps_target(self):
        props = a.report_auto_dual(self.rep("HEAT"), lambda e: True)["context"]["properties"]
        self.assertIn("targetSetpoint", [p["name"] for p in props])

    def test_discover_declares_dual(self):
        r = {"event": {"payload": {"endpoints": [{"endpointId": "climate#trv", "capabilities": [
            {"interface": "Alexa.ThermostatController", "properties": {"supported": [{"name": "targetSetpoint"}]}}]}]}}}
        sup = a.declare_dual_setpoints(r, lambda e: True)["event"]["payload"]["endpoints"][0]["capabilities"][0]["properties"]["supported"]
        self.assertEqual([p["name"] for p in sup], ["targetSetpoint", "lowerSetpoint", "upperSetpoint"])

    def d(self, low, high):
        return {"header": {"namespace": "Alexa.ThermostatController", "name": "SetTargetTemperature"},
                "endpoint": {"endpointId": "climate#trv"},
                "payload": {"lowerSetpoint": {"value": low, "scale": "CELSIUS"}, "upperSetpoint": {"value": high, "scale": "CELSIUS"}}}

    def test_directive_moved_upper_wins(self):
        out = a.single_setpoint_directive(self.d(18.5, 20.0), lambda e: True, lambda e: 18.5)
        self.assertEqual(out["payload"], {"targetSetpoint": {"value": 20.0, "scale": "CELSIUS"}})

    def test_directive_moved_lower_wins(self):
        out = a.single_setpoint_directive(self.d(17.0, 18.5), lambda e: True, lambda e: 18.5)
        self.assertEqual(out["payload"]["targetSetpoint"]["value"], 17.0)

    def test_directive_with_target_untouched(self):
        d = {"header": {"namespace": "Alexa.ThermostatController", "name": "SetTargetTemperature"},
             "endpoint": {"endpointId": "climate#trv"}, "payload": {"targetSetpoint": {"value": 19}}}
        self.assertIs(a.single_setpoint_directive(d, lambda e: True, lambda e: 18), d)


class TemplateTests(unittest.TestCase):
    def test_ac_category_only_for_cooling(self):
        r = {"event": {"payload": {"endpoints": [
            {"endpointId": "climate#ac", "displayCategories": ["THERMOSTAT"]},
            {"endpointId": "climate#trv", "displayCategories": ["THERMOSTAT"]}]}}}
        a.ac_category(r, lambda e: e == "climate.trv")
        eps = r["event"]["payload"]["endpoints"]
        self.assertEqual(eps[0]["displayCategories"], ["AIR_CONDITIONER"])
        self.assertEqual(eps[1]["displayCategories"], ["THERMOSTAT"])

    def test_blinds_discovery_and_report(self):
        r = {"event": {"payload": {"endpoints": [{"endpointId": "cover#r", "displayCategories": ["EXTERIOR_BLIND"], "capabilities": [
            {"interface": "Alexa.PowerController"}, {"interface": "Alexa.RangeController", "instance": "cover.position"},
            {"interface": "Alexa.PlaybackController"}]}]}}}
        a.blinds_as_template(r)
        caps = r["event"]["payload"]["endpoints"][0]["capabilities"]
        self.assertEqual([(c["interface"], c.get("instance")) for c in caps],
                         [("Alexa.RangeController", "Blind.Lift"), ("Alexa.PlaybackController", None)])
        rep = {"event": {"endpoint": {"endpointId": "cover#r"}}, "context": {"properties": [
            {"namespace": "Alexa.PowerController", "name": "powerState"},
            {"namespace": "Alexa.RangeController", "instance": "cover.position", "name": "rangeValue", "value": 40}]}}
        a.blinds_as_template(rep)
        self.assertEqual(rep["context"]["properties"], [{"namespace": "Alexa.RangeController", "instance": "Blind.Lift", "name": "rangeValue", "value": 40}])

    def test_blinds_directive(self):
        d = {"header": {"namespace": "Alexa.RangeController", "name": "SetRangeValue", "instance": "Blind.Lift"},
             "endpoint": {"endpointId": "cover#r"}}
        self.assertEqual(a.blinds_directive(d)["header"]["instance"], "cover.position")
        other = {"header": {"instance": "Blind.Lift"}, "endpoint": {"endpointId": "light#x"}}
        self.assertEqual(a.blinds_directive(other)["header"]["instance"], "Blind.Lift")


if __name__ == "__main__":
    unittest.main()
