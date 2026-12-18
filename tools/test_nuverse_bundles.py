"""Checks of the committed Nuverse schema bundle sets (Data/structures/<version>/).

- every set's manifest.json names a gameVersion with a numeric major.minor (what the
  runtime selects by) and its sha256 entries match the files
- tools/nuverse_schema_generator/master_key_decisions.json reproduces every committed
  bundle's master map: the master keys each master type yields (the generator's
  MasterKeys, ported below) with collisions decided by the file, then the keys a set
  generated with --suite-master-keys took from Sekai.SuiteMaster (listed in its
  manifest), and nothing else
- a set's fieldAdditions (--field-additions) are in their records, each with a source
- the refs a committed bundle cannot resolve are only nested-type refs (Outer/Inner);
  a set generated with --resolve-nested-refs (resolveNestedRefs) has none

Stdlib only; run with `python3 -m unittest discover -s tools -p "test_*.py"`.
"""

import hashlib
import json
import re
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
STRUCTURES = ROOT / "Data" / "structures"
DECISIONS = ROOT / "tools" / "nuverse_schema_generator" / "master_key_decisions.json"
PRIMITIVES = {"null", "boolean", "int", "long", "float", "double", "bytes", "string"}

SPECIAL_MASTER_KEYS = {
    "CustomProfileCollectionGacha": ["customProfileGachas"],
    "CustomProfileCollectionGachaBehavior": ["customProfileGachaBehaviors"],
    "CustomProfileCollectionGachaDetail": ["customProfileGachaDetails"],
    "Font": ["customProfileTextFonts"],
    "Resource": [
        "customProfileCollectionResources",
        "customProfileEtcResources",
        "customProfileGeneralBackgroundResources",
        "customProfileMemberStandingPictureResources",
        "customProfilePlayerInfoResources",
        "customProfileShapeResources",
        "customProfileStoryBackgroundResources",
    ],
    "ResourceExcludeCard": ["customProfileMemberResourceExcludeCards"],
    "TextColor": ["customProfileTextColors"],
}


def camel_case(name):
    """System.Text.Json's JsonNamingPolicy.CamelCase.ConvertName."""
    if not name or not name[0].isupper():
        return name
    chars = list(name)
    for i in range(len(chars)):
        if i == 1 and not chars[i].isupper():
            break
        has_next = i + 1 < len(chars)
        if i > 0 and has_next and not chars[i + 1].isupper():
            if chars[i + 1] == " ":
                chars[i] = chars[i].lower()
            break
        chars[i] = chars[i].lower()
    return "".join(chars)


def master_key_candidates(key):
    yield key
    if key.endswith("y"):
        yield key[:-1] + "ies"
    elif key.endswith("s"):
        yield key
        yield key + "es"
    elif key.endswith(("ch", "sh", "x")):
        yield key + "es"
    else:
        yield key + "s"


def master_keys(type_name):
    """The generator's MasterKeys(name)."""
    bare = type_name[len("Master"):] if type_name.startswith("Master") else type_name
    if bare.endswith("Model") and len(bare) > len("Model"):
        bare = bare[: -len("Model")]
    if not bare:
        return
    key = camel_case(bare).replace("2D", "2d").replace("3D", "3d")
    yield from master_key_candidates(key)
    yield from SPECIAL_MASTER_KEYS.get(bare, [])


def ordinal(name):
    return name.encode("utf-16-be")


def bundle_sets():
    return sorted(p for p in STRUCTURES.iterdir() if (p / "manifest.json").is_file())


def load(path):
    return json.loads(path.read_text(encoding="utf-8"))


def master_types(bundle):
    """(full name as the master map writes it, short name) of every Sekai.*.Master* record.

    A nested type's full name (Outer/Inner) cannot be rebuilt from its record, so it is
    taken from the master map, which writes nested names that way.
    """
    nested = {}
    for value in bundle["master"].values():
        if "/" in value:
            outer, inner = value.rsplit("/", 1)
            nested[(outer.rsplit(".", 1)[0], inner)] = value
    types = []
    for schema in bundle["schemas"]:
        name, namespace = schema["name"], schema.get("namespace", "")
        full = nested.get((namespace, name), f"{namespace}.{name}" if namespace else name)
        if full.startswith("Sekai.") and name.startswith("Master"):
            types.append(full)
    return sorted(set(types), key=ordinal), {
        full: full.rsplit("/", 1)[-1].rsplit(".", 1)[-1] for full in types
    }


def rebuild_master(bundle, decisions):
    """The master map the generator writes for `bundle`'s types with `decisions`, and the
    problems it would refuse to write a bundle for."""
    types, short = master_types(bundle)
    groups = {}
    for full in types:
        for key in master_keys(short[full]):
            if key.strip():
                candidates = groups.setdefault(key, [])
                if full not in candidates:
                    candidates.append(full)
    master, problems, used = {}, [], set()
    for key, candidates in groups.items():
        candidates = sorted(candidates, key=ordinal)
        if len(candidates) == 1:
            master[key] = candidates[0]
            continue
        decision = decisions.get(key)
        if decision is None:
            problems.append(f"{key}: no decision among {candidates}")
            continue
        used.add(key)
        if sorted(decision["candidates"], key=ordinal) != candidates:
            problems.append(f"{key}: decided among {decision['candidates']}, bundle has {candidates}")
        elif decision["use"] not in candidates:
            problems.append(f"{key}: {decision['use']} is not a candidate")
        else:
            master[key] = decision["use"]
    return master, problems, used


def type_refs(node):
    if isinstance(node, str):
        if node not in PRIMITIVES:
            yield node
    elif isinstance(node, list):
        for item in node:
            yield from type_refs(item)
    elif isinstance(node, dict):
        kind = node.get("type")
        if kind == "record":
            for field in node.get("fields", []):
                yield from type_refs(field.get("type"))
        elif kind == "array":
            yield from type_refs(node.get("items"))
        elif kind == "map":
            yield from type_refs(node.get("values"))
        else:
            yield from type_refs(kind)


def unresolved_refs(bundle):
    defined = set()
    for schema in bundle["schemas"]:
        namespace, name = schema.get("namespace", ""), schema["name"]
        defined.add(f"{namespace}.{name}" if namespace and "." not in name else name)
        defined.add(name)
    refs = set()
    for schema in bundle["schemas"]:
        refs.update(type_refs(schema))
    refs.update(bundle["master"].values())
    for mapping in bundle.get("api", []):
        refs.update(field["schema"] for field in mapping.get("fields", []))
    return sorted(refs - defined)


class CamelCaseTest(unittest.TestCase):
    def test_matches_system_text_json(self):
        cases = {
            "Card": "card",
            "URLValue": "urlValue",
            "ID": "id",
            "Costume3D": "costume3D",
            "already": "already",
            "": "",
        }
        for name, expected in cases.items():
            self.assertEqual(camel_case(name), expected, name)

    def test_master_keys(self):
        self.assertEqual(list(master_keys("MasterCostume3DModel")), ["costume3d", "costume3ds"])
        self.assertEqual(list(master_keys("MasterGachaCeilItem")), ["gachaCeilItem", "gachaCeilItems"])
        self.assertEqual(list(master_keys("MasterStory")), ["story", "stories"])
        self.assertEqual(list(master_keys("MasterBonus")), ["bonus", "bonus", "bonuses"])
        self.assertIn("customProfileTextFonts", list(master_keys("MasterFont")))
        self.assertEqual(list(master_keys("Master")), [])


class CommittedBundleSetsTest(unittest.TestCase):
    def test_every_set_has_a_selectable_version_and_matching_digests(self):
        sets = bundle_sets()
        self.assertGreaterEqual(len(sets), 2)
        for path in sets:
            manifest = load(path / "manifest.json")
            version = manifest["gameVersion"]
            self.assertRegex(version, r"^\d+\.\d+(\.\d+)*$", path)
            # A set is named after its gameVersion; a later set from the same client adds -r<N>.
            self.assertRegex(path.name, rf"^{re.escape(version)}(-r\d+)?$", path)
            self.assertIn("nuverse_schema_bundle.json", manifest["sha256"], path)
            for name, digest in manifest["sha256"].items():
                actual = hashlib.sha256((path / name).read_bytes()).hexdigest()
                self.assertEqual(actual, digest, f"{path.name}/{name}")

    def test_decisions_reproduce_every_committed_master_map(self):
        decisions = load(DECISIONS)["decisions"]
        used = set()
        for path in bundle_sets():
            bundle = load(path / "nuverse_schema_bundle.json")
            master, problems, used_here = rebuild_master(bundle, decisions)
            self.assertEqual(problems, [], path.name)
            suite = load(path / "manifest.json").get("suiteMasterKeys", {})
            for key, name in suite.items():
                self.assertNotIn(key, master, f"{path.name}: SuiteMaster key {key} shadows a type-name key")
                master[key] = name
            self.assertEqual(master, bundle["master"], path.name)
            # The generator writes keys in first-appearance order; so do these.
            self.assertEqual(list(master), list(bundle["master"]), path.name)
            used |= used_here
        self.assertEqual(sorted(used), sorted(decisions), "every decision is for a real collision")

    def test_suite_master_keys_name_defined_schemas(self):
        for path in bundle_sets():
            suite = load(path / "manifest.json").get("suiteMasterKeys", {})
            if not suite:
                continue
            bundle = load(path / "nuverse_schema_bundle.json")
            defined = {f"{s.get('namespace', '')}.{s['name']}" for s in bundle["schemas"]}
            for key, name in suite.items():
                self.assertIn(name, defined, f"{path.name}: {key}")
                self.assertEqual(bundle["master"][key], name, f"{path.name}: {key}")

    def test_field_additions_are_in_their_records(self):
        for path in bundle_sets():
            additions = load(path / "manifest.json").get("fieldAdditions", {})
            if not additions:
                continue
            bundle = load(path / "nuverse_schema_bundle.json")
            records = {f"{s.get('namespace', '')}.{s['name']}": s for s in bundle["schemas"]}
            for record, fields in additions.items():
                self.assertIn(record, records, f"{path.name}: {record}")
                have = {(f.get("msgpack_key"), f["name"]) for f in records[record]["fields"]}
                for field in fields:
                    self.assertIn((field["msgpack_key"], field["name"]), have, f"{path.name}: {record}")
                    self.assertTrue(field.get("source"), f"{path.name}: {record}.{field['name']} needs a source")

    def test_decisions_are_well_formed(self):
        for key, decision in load(DECISIONS)["decisions"].items():
            self.assertIn(decision["use"], decision["candidates"], key)
            self.assertGreaterEqual(len(decision["candidates"]), 2, key)
            self.assertEqual(len(set(decision["candidates"])), len(decision["candidates"]), key)

    def test_an_undecided_or_changed_collision_is_refused(self):
        bundle = load(bundle_sets()[-1] / "nuverse_schema_bundle.json")
        decisions = dict(load(DECISIONS)["decisions"])
        decisions.pop("virtualItems")
        decisions["cardExtra"] = {"use": "Sekai.MasterCardExtra", "candidates": ["Sekai.MasterCardExtra", "Sekai.Other"]}
        _, problems, _ = rebuild_master(bundle, decisions)
        self.assertEqual(len(problems), 2, problems)
        self.assertTrue(any(p.startswith("virtualItems: no decision") for p in problems))
        self.assertTrue(any(p.startswith("cardExtra: decided among") for p in problems))

    def test_only_nested_type_refs_are_unresolved(self):
        for path in [*bundle_sets(), STRUCTURES]:
            self.check_unresolved_refs(path)

    def check_unresolved_refs(self, path):
        """A set generated with --resolve-nested-refs (resolveNestedRefs in its manifest)
        leaves no ref unresolved; any other bundle (the root copy has no manifest) keeps
        writing nested-type refs as Outer/Inner, and only those. A manifest that lists
        unresolvedRefs lists exactly these."""
        manifest_path = path / "manifest.json"
        manifest = load(manifest_path) if manifest_path.is_file() else {}
        refs = unresolved_refs(load(path / "nuverse_schema_bundle.json"))
        if "unresolvedRefs" in manifest:
            self.assertEqual(sorted(manifest["unresolvedRefs"]), refs, path)
        if manifest.get("resolveNestedRefs"):
            self.assertEqual(refs, [], path)
            return
        self.assertTrue(refs, path)
        for ref in refs:
            self.assertRegex(ref, r"^Sekai\.[\w.]+/\w+$", f"{path}: {ref}")

    def test_a_set_with_nested_refs_resolved_has_none_left(self):
        import tempfile

        nested = {"type": "record", "name": "Outer", "namespace": "Sekai", "fields": [
            {"name": "inner", "type": "Sekai.Outer/Inner", "msgpack_key": 0}]}
        resolved = {"type": "record", "name": "Outer", "namespace": "Sekai", "fields": [
            {"name": "inner", "type": "Sekai.Outer.Inner", "msgpack_key": 0}]}
        inner = {"type": "record", "name": "Inner", "namespace": "Sekai.Outer", "fields": []}
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp)

            def write(schemas, manifest):
                bundle = {"schemas": schemas, "master": {"outers": "Sekai.Outer"}, "api": []}
                (path / "nuverse_schema_bundle.json").write_text(json.dumps(bundle), encoding="utf-8")
                (path / "manifest.json").write_text(json.dumps(manifest), encoding="utf-8")

            write([inner, resolved], {"resolveNestedRefs": True, "unresolvedRefs": []})
            self.check_unresolved_refs(path)
            write([inner, nested], {"resolveNestedRefs": False})
            self.check_unresolved_refs(path)
            # A set that claims to resolve nested refs but leaves one is refused, as is
            # one that writes them the old way and has none.
            write([inner, nested], {"resolveNestedRefs": True})
            with self.assertRaises(AssertionError):
                self.check_unresolved_refs(path)
            write([inner, resolved], {"resolveNestedRefs": False})
            with self.assertRaises(AssertionError):
                self.check_unresolved_refs(path)


if __name__ == "__main__":
    unittest.main()
