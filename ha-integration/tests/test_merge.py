"""Pure-Python tests for merge.py: python3 -m unittest."""

import importlib.util
import pathlib
import unittest

_PATH = pathlib.Path(__file__).parent.parent / "custom_components" / "aws_hass_bridge" / "merge.py"
_SPEC = importlib.util.spec_from_file_location("ahb_merge", _PATH)
m = importlib.util.module_from_spec(_SPEC)
_SPEC.loader.exec_module(m)  # type: ignore[union-attr]


def cap(i, **kw):
    return {"type": "AlexaInterface", "interface": i, "version": "3", **kw}


def primary():
    return {
        "endpointId": "climate#buero", "friendlyName": "Thermostat Büro",
        "displayCategories": ["THERMOSTAT"],
        "cookie": {"x": "1"},
        "capabilities": [cap("Alexa.ThermostatController"), cap("Alexa.TemperatureSensor"),
                         cap("Alexa.EndpointHealth"), cap("Alexa")],
    }


def switch_ep():
    return {"endpointId": "switch#boost", "friendlyName": "Boost",
            "capabilities": [cap("Alexa.PowerController"), cap("Alexa.EndpointHealth"), cap("Alexa")]}


def sec(eid, **kw):
    return {"entity_id": eid, "endpoint": None, "name": None, "state": None, "unit": None, **kw}


def by_instance(ep, instance):
    return next(c for c in ep["capabilities"] if c.get("instance") == instance)


class CapabilityTests(unittest.TestCase):
    def test_power_becomes_toggle(self):
        ep, plan = m.merge_endpoint(primary(), [sec("switch.boost", endpoint=switch_ep(), name="Boost")], "de-DE")
        t = by_instance(ep, "switch.boost|power")
        self.assertEqual(t["interface"], "Alexa.ToggleController")
        self.assertEqual(t["properties"], {"supported": [{"name": "toggleState"}],
                                           "proactivelyReported": True, "retrievable": True})
        self.assertEqual(t["capabilityResources"]["friendlyNames"][0]["value"],
                         {"text": "Boost", "locale": "de-DE"})
        self.assertEqual(plan[0]["power"], True)
        # no PowerController added, health/Alexa not duplicated
        names = [c["interface"] for c in ep["capabilities"]]
        self.assertNotIn("Alexa.PowerController", names)
        self.assertEqual(names.count("Alexa.EndpointHealth"), 1)
        self.assertEqual(names.count("Alexa"), 1)

    def test_name_falls_back_to_endpoint_friendly_name_then_id(self):
        ep, _ = m.merge_endpoint(primary(), [sec("switch.boost", endpoint=switch_ep())], "de-DE")
        self.assertEqual(by_instance(ep, "switch.boost|power")["capabilityResources"]["friendlyNames"][0]["value"]["text"], "Boost")
        e2 = switch_ep(); del e2["friendlyName"]
        ep, _ = m.merge_endpoint(primary(), [sec("switch.boost", endpoint=e2)], "de-DE")
        self.assertEqual(by_instance(ep, "switch.boost|power")["capabilityResources"]["friendlyNames"][0]["value"]["text"], "switch.boost")

    def test_instance_interfaces_copied_with_rewritten_instance(self):
        fan = {"endpointId": "fan#f", "capabilities": [
            cap("Alexa.PowerController"),
            cap("Alexa.ToggleController", instance="fan.oscillating"),
            cap("Alexa.RangeController", instance="fan.speed"),
            cap("Alexa.ModeController", instance="fan.direction")]}
        ep, plan = m.merge_endpoint(primary(), [sec("fan.f", endpoint=fan)], "de-DE")
        for inst in ("fan.oscillating", "fan.speed", "fan.direction"):
            self.assertIsNotNone(by_instance(ep, f"fan.f|{inst}"))
        self.assertEqual(plan[0]["instances"], ["fan.oscillating", "fan.speed", "fan.direction"])
        # original untouched
        self.assertEqual(fan["capabilities"][1]["instance"], "fan.oscillating")

    def test_sensor_interfaces_added_once(self):
        door = {"endpointId": "binary_sensor#d", "capabilities": [cap("Alexa.ContactSensor"), cap("Alexa.EndpointHealth")]}
        temp = {"endpointId": "sensor#t", "capabilities": [cap("Alexa.TemperatureSensor")]}
        ep, plan = m.merge_endpoint(primary(), [sec("binary_sensor.d", endpoint=door), sec("sensor.t", endpoint=temp)], "de-DE")
        names = [c["interface"] for c in ep["capabilities"]]
        self.assertEqual(names.count("Alexa.ContactSensor"), 1)
        self.assertEqual(names.count("Alexa.TemperatureSensor"), 1)  # primary's, secondary skipped
        self.assertEqual([p["entity_id"] for p in plan], ["binary_sensor.d"])
        self.assertEqual(ep["cookie"]["ahb_merged"], "binary_sensor.d")

    def test_two_secondaries_same_sensor_interface(self):
        a = {"capabilities": [cap("Alexa.MotionSensor")]}
        b = {"capabilities": [cap("Alexa.MotionSensor")]}
        ep, plan = m.merge_endpoint(primary(), [sec("binary_sensor.b", endpoint=b), sec("binary_sensor.a", endpoint=a)], "de-DE")
        self.assertEqual([p["entity_id"] for p in plan], ["binary_sensor.a"])
        self.assertEqual([c["interface"] for c in ep["capabilities"]].count("Alexa.MotionSensor"), 1)

    def test_controller_of_secondary_not_taken_over(self):
        light = {"capabilities": [cap("Alexa.PowerController"), cap("Alexa.BrightnessController"),
                                  cap("Alexa.ThermostatController")]}
        ep, _ = m.merge_endpoint(primary(), [sec("light.l", endpoint=light)], "de-DE")
        names = [c["interface"] for c in ep["capabilities"]]
        self.assertNotIn("Alexa.BrightnessController", names)
        self.assertEqual(names.count("Alexa.ThermostatController"), 1)

    def test_numeric_sensor_percent(self):
        ep, plan = m.merge_endpoint(primary(), [sec("sensor.hum", state="55", unit="%", name="Luftfeuchte")], "de-DE")
        c = by_instance(ep, "sensor.hum|value")
        self.assertEqual(c["interface"], "Alexa.RangeController")
        self.assertTrue(c["properties"]["nonControllable"])
        self.assertEqual(c["properties"]["supported"], [{"name": "rangeValue"}])
        self.assertEqual(c["configuration"], {
            "supportedRange": {"minimumValue": 0, "maximumValue": 100, "precision": 1},
            "unitOfMeasure": "Alexa.Unit.Percent"})
        self.assertTrue(plan[0]["range"])

    def test_numeric_sensor_celsius_and_other_unit(self):
        ep, _ = m.merge_endpoint(primary(), [sec("sensor.t", state="21.5", unit="°C"),
                                             sec("sensor.p", state="1013", unit="hPa")], "de-DE")
        t, p = by_instance(ep, "sensor.t|value"), by_instance(ep, "sensor.p|value")
        self.assertEqual(t["configuration"]["unitOfMeasure"], "Alexa.Unit.Temperature.Celsius")
        self.assertEqual(t["configuration"]["supportedRange"],
                         {"minimumValue": -1000, "maximumValue": 100000, "precision": 0.1})
        self.assertNotIn("unitOfMeasure", p["configuration"])

    def test_non_numeric_or_unitless_sensor_skipped(self):
        ep, plan = m.merge_endpoint(primary(), [sec("sensor.s", state="on", unit="x"),
                                                sec("sensor.u", state="5", unit=None),
                                                sec("button.b", state="5", unit="%")], "de-DE")
        self.assertEqual(plan, [])
        self.assertEqual(ep["capabilities"], primary()["capabilities"])
        self.assertEqual(ep["cookie"], {"x": "1"})

    def test_unavailable_numeric_sensor_still_declared(self):
        ep, plan = m.merge_endpoint(primary(), [sec("sensor.bat", state="unavailable", unit="%")], "de-DE")
        self.assertEqual(len(plan), 1)

    def test_cookie_merged_with_existing(self):
        p = primary(); p["cookie"]["ahb_merged"] = "sensor.old"
        ep, _ = m.merge_endpoint(p, [sec("sensor.hum", state="5", unit="%")], "de-DE")
        self.assertEqual(ep["cookie"], {"x": "1", "ahb_merged": "sensor.hum,sensor.old"})
        self.assertNotIn("ahb_merged", p["cookie"].get("y", {}))

    def test_primary_not_mutated(self):
        p = primary()
        m.merge_endpoint(p, [sec("sensor.hum", state="5", unit="%")], "de-DE")
        self.assertEqual(p, primary())

    def test_no_cookie_when_nothing_merged(self):
        p = primary(); del p["cookie"]
        ep, _ = m.merge_endpoint(p, [], "de-DE")
        self.assertNotIn("cookie", ep)


class StateTests(unittest.TestCase):
    PROPS = [{"namespace": "Alexa.ThermostatController", "name": "thermostatMode", "value": "HEAT",
              "timeOfSample": "T", "uncertaintyInMilliseconds": 0}]

    def plan(self):
        return [
            {"entity_id": "sensor.hum", "interfaces": [], "power": False, "range": True, "instances": []},
            {"entity_id": "switch.boost", "interfaces": [], "power": True, "range": False, "instances": []},
            {"entity_id": "fan.f", "interfaces": [], "power": False, "range": False, "instances": ["fan.speed"]},
            {"entity_id": "binary_sensor.d", "interfaces": ["Alexa.ContactSensor"], "power": False, "range": False, "instances": []},
        ]

    def inputs(self):
        return {
            "sensor.hum": {"state": "55.5", "properties": None},
            "switch.boost": {"state": "on", "properties": [
                {"namespace": "Alexa.PowerController", "name": "powerState", "value": "ON", "timeOfSample": "T2", "uncertaintyInMilliseconds": 0},
                {"namespace": "Alexa.EndpointHealth", "name": "connectivity", "value": {"value": "OK"}, "timeOfSample": "T2", "uncertaintyInMilliseconds": 0}]},
            "fan.f": {"state": "on", "properties": [
                {"namespace": "Alexa.RangeController", "instance": "fan.speed", "name": "rangeValue", "value": 3, "timeOfSample": "T", "uncertaintyInMilliseconds": 0},
                {"namespace": "Alexa.RangeController", "instance": "fan.other", "name": "rangeValue", "value": 9, "timeOfSample": "T", "uncertaintyInMilliseconds": 0}]},
            "binary_sensor.d": {"state": "on", "properties": [
                {"namespace": "Alexa.ContactSensor", "name": "detectionState", "value": "DETECTED", "timeOfSample": "T", "uncertaintyInMilliseconds": 0}]},
        }

    def find(self, props, ns, name, instance=None):
        return [p for p in props if p["namespace"] == ns and p["name"] == name and p.get("instance") == instance]

    def test_merge_all_kinds(self):
        out = m.merge_state(self.PROPS, self.plan(), self.inputs())
        r = self.find(out, "Alexa.RangeController", "rangeValue", "sensor.hum|value")[0]
        self.assertEqual(r["value"], 55.5)
        self.assertEqual(r["timeOfSample"], "T")
        t = self.find(out, "Alexa.ToggleController", "toggleState", "switch.boost|power")[0]
        self.assertEqual(t["value"], "ON")
        self.assertEqual(t["timeOfSample"], "T2")
        self.assertEqual(self.find(out, "Alexa.RangeController", "rangeValue", "fan.f|fan.speed")[0]["value"], 3)
        self.assertEqual(self.find(out, "Alexa.RangeController", "rangeValue", "fan.f|fan.other"), [])
        self.assertEqual(len(self.find(out, "Alexa.ContactSensor", "detectionState")), 1)
        self.assertEqual(self.find(out, "Alexa.EndpointHealth", "connectivity"), [])
        self.assertEqual(len(out), 1 + 4)
        self.assertEqual(len(self.PROPS), 1)  # input untouched

    def test_off_state(self):
        i = self.inputs()
        i["switch.boost"]["properties"][0]["value"] = "OFF"
        out = m.merge_state(self.PROPS, self.plan(), i)
        self.assertEqual(self.find(out, "Alexa.ToggleController", "toggleState", "switch.boost|power")[0]["value"], "OFF")

    def test_unavailable_secondary_skipped(self):
        i = self.inputs()
        i["sensor.hum"]["state"] = "unavailable"
        i["switch.boost"]["state"] = "unavailable"
        out = m.merge_state(self.PROPS, self.plan(), i)
        self.assertEqual(self.find(out, "Alexa.RangeController", "rangeValue", "sensor.hum|value"), [])
        self.assertEqual(self.find(out, "Alexa.ToggleController", "toggleState", "switch.boost|power"), [])

    def test_failed_report_and_unknown_numeric_skipped(self):
        i = self.inputs()
        i["switch.boost"]["properties"] = None
        i["sensor.hum"]["state"] = "unknown"
        out = m.merge_state(self.PROPS, self.plan(), i)
        self.assertEqual(len(out), 1 + 2)

    def test_missing_inputs_skip(self):
        out = m.merge_state(self.PROPS, self.plan(), {})
        self.assertEqual(out, self.PROPS)

    def test_no_duplicates_on_repeat(self):
        once = m.merge_state(self.PROPS, self.plan(), self.inputs())
        twice = m.merge_state(once, self.plan(), self.inputs())
        self.assertEqual(once, twice)

    def test_response_state_in_place(self):
        resp = {"event": {"header": {}}, "context": {"properties": list(self.PROPS)}}
        m.merge_response_state(resp, self.plan(), self.inputs())
        self.assertEqual(len(resp["context"]["properties"]), 5)
        resp2 = {"event": {"header": {}}}
        self.assertEqual(m.merge_response_state(resp2, self.plan(), self.inputs()), resp2)


def directive(ns, name, instance=None, eid="climate#buero"):
    h = {"namespace": ns, "name": name, "payloadVersion": "3", "messageId": "m", "correlationToken": "tok"}
    if instance:
        h["instance"] = instance
    return {"header": h, "endpoint": {"endpointId": eid, "scope": {"type": "BearerToken", "token": "t"}, "cookie": {}},
            "payload": {"x": 1}}


class RouteTests(unittest.TestCase):
    def test_plain_directive_not_routed(self):
        self.assertIsNone(m.route_directive(directive("Alexa.PowerController", "TurnOn")))
        self.assertIsNone(m.route_directive(directive("Alexa.ToggleController", "TurnOn", "fan.oscillating")))
        self.assertIsNone(m.route_directive({}))

    def test_power_toggle_translated(self):
        for name in ("TurnOn", "TurnOff"):
            r = m.route_directive(directive("Alexa.ToggleController", name, "switch.boost|power"))
            d = r["directive"]
            self.assertEqual(r["entity_id"], "switch.boost")
            self.assertIsNone(r["error"])
            self.assertEqual(d["header"]["namespace"], "Alexa.PowerController")
            self.assertEqual(d["header"]["name"], name)
            self.assertNotIn("instance", d["header"])
            self.assertEqual(d["header"]["correlationToken"], "tok")
            self.assertEqual(d["endpoint"]["endpointId"], "switch#boost")
            self.assertEqual(d["endpoint"]["scope"]["token"], "t")
            self.assertEqual(d["payload"], {})

    def test_power_other_directive_is_invalid(self):
        r = m.route_directive(directive("Alexa.RangeController", "SetRangeValue", "switch.boost|power"))
        self.assertIsNone(r["directive"])
        self.assertEqual(r["error"][0], "INVALID_DIRECTIVE")

    def test_instance_forwarded_with_original(self):
        r = m.route_directive(directive("Alexa.RangeController", "SetRangeValue", "fan.f|fan.speed"))
        d = r["directive"]
        self.assertEqual(d["header"]["instance"], "fan.speed")
        self.assertEqual(d["header"]["namespace"], "Alexa.RangeController")
        self.assertEqual(d["endpoint"]["endpointId"], "fan#f")
        self.assertEqual(d["payload"], {"x": 1})

    def test_read_only_range_invalid(self):
        r = m.route_directive(directive("Alexa.RangeController", "SetRangeValue", "sensor.hum|value"))
        self.assertIsNone(r["directive"])
        self.assertEqual(r["error"][0], "INVALID_DIRECTIVE")

    def test_malformed_instances_not_routed(self):
        for inst in ("nodot|x", "a.b|", "|power"):
            self.assertIsNone(m.route_directive(directive("Alexa.ToggleController", "TurnOn", inst)), inst)

    def test_error_response_shape(self):
        d = directive("Alexa.RangeController", "SetRangeValue", "sensor.hum|value")
        e = m.error_response(d, "INVALID_DIRECTIVE", "nope")
        self.assertEqual(e["event"]["header"]["name"], "ErrorResponse")
        self.assertEqual(e["event"]["header"]["correlationToken"], "tok")
        self.assertEqual(e["event"]["payload"], {"type": "INVALID_DIRECTIVE", "message": "nope"})
        self.assertEqual(e["event"]["endpoint"]["endpointId"], "climate#buero")

    def test_report_state_directive_and_control_response(self):
        d = directive("Alexa.ToggleController", "TurnOn", "switch.boost|power")
        rs = m.report_state_directive(d)
        self.assertEqual(rs["header"]["name"], "ReportState")
        self.assertEqual(rs["header"]["correlationToken"], "tok")
        self.assertEqual(rs["endpoint"]["endpointId"], "climate#buero")
        report = {"event": {"header": {"namespace": "Alexa", "name": "StateReport", "messageId": "x",
                                       "correlationToken": "other", "payloadVersion": "3"},
                            "endpoint": {"endpointId": "climate#buero"}, "payload": {}},
                  "context": {"properties": [{"name": "a"}]}}
        resp = m.as_control_response(report, d)
        self.assertEqual(resp["event"]["header"]["name"], "Response")
        self.assertEqual(resp["event"]["header"]["correlationToken"], "tok")
        self.assertEqual(resp["event"]["endpoint"]["endpointId"], "climate#buero")
        self.assertEqual(resp["context"], report["context"])
        self.assertEqual(report["event"]["header"]["name"], "StateReport")  # not mutated
        err = m.error_response(d, "ENDPOINT_UNREACHABLE", "x")
        self.assertIs(m.as_control_response(err, d), err)

    def test_retarget_response(self):
        r = {"event": {"header": {"name": "ErrorResponse"}, "endpoint": {"endpointId": "switch#boost"}, "payload": {}}}
        m.retarget_response(r, {"endpointId": "climate#buero"})
        self.assertEqual(r["event"]["endpoint"]["endpointId"], "climate#buero")


class GroupTests(unittest.TestCase):
    def row(self, eid, dev="d1", expose=False, secondary=False):
        return {"entity_id": eid, "device_id": dev, "expose": expose, "secondary": secondary}

    def test_basic_group(self):
        g, w = m.build_groups([self.row("climate.a", expose=True), self.row("sensor.b", secondary=True),
                               self.row("switch.a", secondary=True)])
        self.assertEqual(g, {"climate.a": ["sensor.b", "switch.a"]})
        self.assertEqual(w, [])

    def test_secondary_without_primary_or_device_ignored(self):
        g, w = m.build_groups([self.row("sensor.b", secondary=True), self.row("sensor.c", dev=None, secondary=True),
                               self.row("climate.x", dev="d2", expose=True)])
        self.assertEqual(g, {})

    def test_several_primaries_first_wins_with_warning(self):
        g, w = m.build_groups([self.row("switch.z", expose=True), self.row("climate.a", expose=True),
                               self.row("sensor.b", secondary=True)])
        self.assertEqual(g, {"climate.a": ["sensor.b"]})
        self.assertEqual(len(w), 1)

    def test_secondary_with_expose_label_warns_and_is_not_primary(self):
        g, w = m.build_groups([self.row("climate.a", expose=True),
                               self.row("sensor.b", expose=True, secondary=True)])
        self.assertEqual(g, {"climate.a": ["sensor.b"]})
        self.assertEqual(len(w), 1)
        g, _ = m.build_groups([self.row("sensor.b", expose=True, secondary=True)])
        self.assertEqual(g, {})

    def test_devices_independent(self):
        g, _ = m.build_groups([self.row("climate.a", expose=True), self.row("sensor.a", secondary=True),
                               self.row("climate.b", dev="d2", expose=True), self.row("sensor.b", dev="d2", secondary=True)])
        self.assertEqual(g, {"climate.a": ["sensor.a"], "climate.b": ["sensor.b"]})


class MiscTests(unittest.TestCase):
    def test_helpers(self):
        self.assertEqual(m.split_instance("switch.x|power"), ("switch.x", "power"))
        self.assertIsNone(m.split_instance("fan.oscillating"))
        self.assertIsNone(m.split_instance(None))
        self.assertEqual(m.entity_to_endpoint("switch.x"), "switch#x")
        self.assertEqual(m.endpoint_to_entity("switch#x"), "switch.x")
        self.assertEqual(m.response_endpoint_id({"event": {"endpoint": {"endpointId": "a#b"}}}), "a#b")
        self.assertIsNone(m.response_endpoint_id({}))
        self.assertTrue(m.is_error({"event": {"header": {"name": "ErrorResponse"}}}))
        self.assertFalse(m.is_error({"event": {"header": {"name": "StateReport"}}}))


class ContactOfSwitchTests(unittest.TestCase):
    def test_contact_sensor_of_switch_is_dropped(self):
        prim = {"endpointId": "climate#a", "capabilities": [{"interface": "Alexa.ThermostatController"}]}
        sec = {"entity_id": "switch.b", "name": "Boost", "state": "off", "unit": None, "endpoint": {
            "endpointId": "switch#b", "capabilities": [
                {"interface": "Alexa.PowerController"}, {"interface": "Alexa.ContactSensor"}]}}
        ep, _ = m.merge_endpoint(prim, [sec], "de-DE")
        self.assertEqual([c["interface"] for c in ep["capabilities"]],
                         ["Alexa.ThermostatController", "Alexa.ToggleController"])


class SelectRowsTests(unittest.TestCase):
    def e(self, eid, labels=(), dev="d1", **kw):
        return {"entity_id": eid, "device_id": dev, "labels": set(labels), **kw}

    def test_exposed_key_replaces_label(self):
        ents = [self.e("light.a", exposed=True), self.e("sensor.h", exposed=False), self.e("light.m", {"M"}, exposed=True)]
        rows = m.select_rows(ents, None, "M", None, True)
        self.assertEqual([(r["entity_id"], r["expose"], r["secondary"]) for r in rows],
                         [("light.a", True, False), ("sensor.h", False, True), ("light.m", False, True)])

    def test_label_mode_only_labelled(self):
        rows = m.select_rows([self.e("climate.a", {"X"}), self.e("sensor.h"), self.e("sensor.z", {"M"})], "X", "M", None, False)
        self.assertEqual([(r["entity_id"], r["expose"], r["secondary"]) for r in rows],
                         [("climate.a", True, False), ("sensor.z", False, True)])

    def test_device_mode_takes_device_entities_but_not_settings(self):
        rows = m.select_rows([
            self.e("climate.a", {"X"}), self.e("sensor.h"), self.e("switch.cfg", category="config"),
            self.e("sensor.ip", category="diagnostic"), self.e("sensor.bat", category="diagnostic", device_class="battery"),
            self.e("sensor.off", disabled=True), self.e("sensor.hid", hidden=True), self.e("sensor.nodev", dev=None),
            self.e("sensor.never", {"N"}),
        ], "X", "M", "N", True)
        self.assertEqual(sorted(r["entity_id"] for r in rows if r["secondary"]), ["sensor.bat", "sensor.h"])
        groups, _ = m.build_groups(rows)
        self.assertEqual(groups, {"climate.a": ["sensor.bat", "sensor.h"]})

    def test_device_mode_never_pulls_controllable_domains(self):
        ents = [self.e("light.a", {"X"}), self.e("sensor.p")] + [
            self.e(f"{d}.x") for d in ("climate", "lock", "alarm_control_panel", "cover", "valve", "water_heater")
        ] + [self.e("lock.explicit", {"M"})]
        rows = m.select_rows(ents, "X", "M", None, True)
        self.assertEqual(sorted(r["entity_id"] for r in rows if r["secondary"]), ["lock.explicit", "sensor.p"])

    def test_device_mode_keeps_other_exposed_entities_separate(self):
        rows = m.select_rows([self.e("light.flood", {"X"}), self.e("binary_sensor.motion", {"X"}), self.e("sensor.p")], "X", "M", None, True)
        groups, _ = m.build_groups(rows)
        self.assertEqual(groups, {"binary_sensor.motion": ["sensor.p"]})

    def test_label_mode_keeps_other_exposed_entities_separate(self):
        rows = m.select_rows([self.e("light.a", {"X"}), self.e("light.b", {"X"}), self.e("sensor.p", {"M"})], "X", "M", None, False)
        groups, warnings = m.build_groups(rows)
        self.assertEqual(groups, {"light.a": ["sensor.p"]})
        self.assertTrue(warnings)


class InstanceNameTests(unittest.TestCase):
    def test_copied_instances_get_entity_names_and_unique(self):
        generic = {"interface": "Alexa.RangeController", "instance": "number.value",
                   "capabilityResources": {"friendlyNames": [{"@type": "asset", "value": {"assetId": "Alexa.Setting.Preset"}}]}}
        prim = {"endpointId": "light#a", "capabilities": [{"interface": "Alexa.PowerController"}]}
        secs = [
            {"entity_id": f"number.{x}", "name": "Zoom", "state": "1", "unit": None,
             "endpoint": {"endpointId": f"number#{x}", "capabilities": [dict(generic)]}}
            for x in ("a", "b")
        ]
        ep, _ = m.merge_endpoint(prim, secs, "de-DE")
        names = [c["capabilityResources"]["friendlyNames"][0]["value"]["text"] for c in ep["capabilities"] if c.get("instance")]
        self.assertEqual(names, ["Zoom", "Zoom 2"])


class UnitNameTests(unittest.TestCase):
    def test_unit_in_name_when_alexa_has_none(self):
        c = m.range_from_sensor("sensor.p", "W", "Leistung", "de-DE")
        self.assertEqual(c["capabilityResources"]["friendlyNames"][0]["value"]["text"], "Leistung in W")
        c = m.range_from_sensor("sensor.f", "m³/h", "Durchfluss", "de-DE")
        self.assertEqual(c["capabilityResources"]["friendlyNames"][0]["value"]["text"], "Durchfluss")
        c = m.range_from_sensor("sensor.h", "%", "Feuchte", "de-DE")
        self.assertEqual(c["capabilityResources"]["friendlyNames"][0]["value"]["text"], "Feuchte")


if __name__ == "__main__":
    unittest.main()
