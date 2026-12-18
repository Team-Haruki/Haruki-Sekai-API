using System.Security.Cryptography;
using System.Text.Json;
using System.Text.Json.Nodes;
using Mono.Cecil;

// Usage (every path is an argument; nothing refers to a developer machine):
//
//   dotnet run -- <DummyDll dir> <output> --game-version <x.y.z> --source-region <cn|tw|kr>
//       --decisions <master_key_decisions.json> [--provenance <text>]
//       [--resolve-nested-refs] [--allow-undecided-collisions] [--suite-master-keys]
//       [--field-additions <field_additions.json>]
//
// <output> is a bundle set directory (Data/structures/<game-version>/), or a path ending in
// .json for the bundle file itself; manifest.json is written next to the bundle.
//
// Exit codes: 0 written; 1 input missing; 2 usage; 3 a master-key collision has no
// matching decision; 4 refs left unresolved under --resolve-nested-refs.

var options = Options.Parse(args);
if (options == null)
{
    Console.Error.WriteLine(Options.Usage);
    return 2;
}

var assemblyPath = Path.Combine(options.DummyDll, "Assembly-CSharp.dll");
if (!File.Exists(assemblyPath))
{
    Console.Error.WriteLine($"Assembly-CSharp.dll not found: {assemblyPath}");
    return 1;
}
if (!File.Exists(options.Decisions))
{
    Console.Error.WriteLine($"Decisions file not found: {options.Decisions}");
    return 1;
}
var decisions = MasterKeyDecisions.Load(options.Decisions);

var resolver = new DefaultAssemblyResolver();
resolver.AddSearchDirectory(options.DummyDll);
var readerParameters = new ReaderParameters { AssemblyResolver = resolver };
var assembly = AssemblyDefinition.ReadAssembly(assemblyPath, readerParameters);

var allTypes = assembly.MainModule.Types
    .SelectMany(FlattenTypes)
    .Where(t => t.FullName.StartsWith("Sekai.", StringComparison.Ordinal))
    .Where(HasMessagePackObject)
    .ToDictionary(t => t.FullName, t => t);

var roots = allTypes.Values
    .Where(t => IsMasterType(t)
        || t.FullName.StartsWith("Sekai.User", StringComparison.Ordinal))
    .OrderBy(t => t.FullName, StringComparer.Ordinal)
    .ToList();

var names = new TypeNames(options.ResolveNestedRefs);
var generator = new SchemaGenerator(allTypes, names);
foreach (var root in roots)
{
    generator.Include(root);
}

// --suite-master-keys: Sekai.SuiteMaster is the object the client decodes the master
// payload into, and its fields' [Key("...")] are the payload's table names. A table the
// type-name rule below cannot name (an irregular type name, a type not named Master*) is
// added from it with its element type, but only when that type is positional (int
// [Key]s): its rows arrive as arrays and pass through unrestored without a schema. A type
// keyed by name arrives as objects that already carry their field names; a schema would
// only reorder them (and rename a compact table's __ENUM__), so it stays unmapped. Keys
// the rule yields keep their type, so every table an older set restores restores the
// same way.
var suiteKeys = new List<(string Key, TypeDefinition Type)>();
if (options.SuiteMasterKeys)
{
    if (!allTypes.TryGetValue("Sekai.SuiteMaster", out var suiteMaster))
    {
        Console.Error.WriteLine("Sekai.SuiteMaster (a MessagePackObject) not found in Assembly-CSharp.dll");
        return 1;
    }
    foreach (var field in suiteMaster.Fields.Where(f => !f.IsStatic))
    {
        var key = SchemaGenerator.MessagePackKey(field.CustomAttributes).StringKey;
        if (string.IsNullOrWhiteSpace(key))
        {
            continue;
        }
        var elementType = field.FieldType is ArrayType array ? array.ElementType : field.FieldType;
        if (!allTypes.TryGetValue(elementType.FullName, out var element))
        {
            Console.Error.WriteLine(
                $"warning: SuiteMaster.{key}: {elementType.FullName} is not a Sekai MessagePackObject; left unmapped");
            continue;
        }
        if (!SchemaGenerator.MessagePackFields(element).Any(f =>
                SchemaGenerator.MessagePackKey(f.CustomAttributes).IntKey != null))
        {
            Console.Error.WriteLine($"SuiteMaster.{key}: {element.FullName} is keyed by name; its rows carry their field names (left unmapped)");
            continue;
        }
        suiteKeys.Add((key, element));
        generator.Include(element);
    }
}

var schemas = generator.Schemas
    .OrderBy(node => QualifiedName(node), StringComparer.Ordinal)
    .ToArray();

// --field-additions: positional fields the DLL does not declare yet but the payload carries
// (a newer server than the client the DLL came from). Each entry names the record, the
// position, the field name and type, and where the name comes from (for example the same
// table in a CP region, whose payload is keyed by name). Without one the extra value is
// dropped at restore time ("more array positions than its schema").
string[] AvroPrimitives = ["boolean", "int", "long", "float", "double", "string", "bytes"];
var fieldAdditions = new JsonObject();
if (options.FieldAdditions != null)
{
    if (!File.Exists(options.FieldAdditions))
    {
        Console.Error.WriteLine($"Field additions file not found: {options.FieldAdditions}");
        return 1;
    }
    var additions = JsonNode.Parse(File.ReadAllText(options.FieldAdditions))!["additions"]!.AsObject();
    foreach (var (record, list) in additions)
    {
        var schema = schemas.Select(n => n.AsObject()).FirstOrDefault(n => QualifiedName(n) == record);
        if (schema == null)
        {
            Console.Error.WriteLine($"Field addition for {record}: no such record in the bundle");
            return 1;
        }
        var fields = schema["fields"]!.AsArray();
        foreach (var addition in list!.AsArray())
        {
            var position = addition!["msgpack_key"]!.GetValue<int>();
            var name = addition["name"]!.GetValue<string>();
            var type = addition["type"];
            if (position < 0)
            {
                Console.Error.WriteLine($"Field addition {record}.{name}: msgpack_key {position} is not a position (>= 0)");
                return 1;
            }
            if (type?.GetValueKind() != JsonValueKind.String
                || !AvroPrimitives.Contains(type.GetValue<string>()))
            {
                Console.Error.WriteLine($"Field addition {record}.{name}: type must be one of {string.Join(", ", AvroPrimitives)}");
                return 1;
            }
            if (fields.Any(f => f?["msgpack_key"]?.GetValueKind() == JsonValueKind.Number
                    && f["msgpack_key"]!.GetValue<int>() == position)
                || fields.Any(f => f?["name"]?.GetValue<string>() == name))
            {
                // The DLL declares it now: the addition is obsolete.
                Console.Error.WriteLine($"Field addition {record}[{position}] {name}: already declared by the DLL; drop it from the file");
                return 1;
            }
            fields.Add(new JsonObject
            {
                ["name"] = name,
                ["type"] = type.DeepClone(),
                ["msgpack_key"] = position,
            });
        }
        fieldAdditions[record] = list.DeepClone();
    }
}

// Every key a master type yields, with every type that yields it, in the order the keys
// first appear (roots in ordinal full-name order): the bundle's master map order.
var candidates = roots
    .Where(IsMasterType)
    .SelectMany(t => MasterKeys(t.Name).Select(key => new KeyValuePair<string, string>(key, names.RefName(t))))
    .Where(kv => !string.IsNullOrWhiteSpace(kv.Key))
    .GroupBy(kv => kv.Key, StringComparer.Ordinal)
    .Select(g => (Key: g.Key, Types: g.Select(kv => kv.Value).Distinct(StringComparer.Ordinal)
        .OrderBy(n => n, StringComparer.Ordinal).ToList()))
    .ToList();

var master = new JsonObject();
var collisions = new JsonObject();
var problems = new List<string>();
foreach (var (key, types) in candidates)
{
    if (types.Count == 1)
    {
        master[key] = types[0];
        continue;
    }
    var chosen = decisions.Resolve(key, types, out var problem);
    if (chosen == null)
    {
        problems.Add(problem!);
        if (!options.AllowUndecidedCollisions)
        {
            continue;
        }
        // The rule before decisions were explicit: the first full name in ordinal order.
        chosen = types[0];
        Console.Error.WriteLine($"warning: {problem}; using {chosen} (--allow-undecided-collisions)");
    }
    master[key] = chosen;
    collisions[key] = chosen;
}
var suiteAdded = new JsonObject();
foreach (var (key, type) in suiteKeys)
{
    var name = names.RefName(type);
    if (candidates.Any(c => c.Key == key))
    {
        // The rule names this key (possibly through a decision): keep its type.
        var kept = master[key]?.GetValue<string>();
        if (kept != null && kept != name)
        {
            Console.Error.WriteLine($"warning: master key {key} keeps {kept}; SuiteMaster declares {name}");
        }
        continue;
    }
    if (!suiteAdded.ContainsKey(key))
    {
        master[key] = name;
        suiteAdded[key] = name;
    }
}
foreach (var unused in decisions.Unused())
{
    Console.Error.WriteLine($"warning: decision for master key {unused} matches no collision in this DLL");
}
if (problems.Count > 0 && !options.AllowUndecidedCollisions)
{
    Console.Error.WriteLine("Master-key collisions without a matching decision (add or fix them in the decisions file):");
    foreach (var problem in problems)
    {
        Console.Error.WriteLine($"  {problem}");
    }
    return 3;
}

var api = new JsonArray
{
    ApiMapping("/user/{userId}/{targetUserId}/profile", new []
    {
        FieldMapping("userHonors[]", "Sekai.UserHonor"),
        FieldMapping("userProfileHonors[]", "Sekai.UserProfileHonor")
    }),
    ApiMapping("/user/{userId}/event/{eventId}/ranking", new []
    {
        FieldMapping("rankings[].userCard", "Sekai.UserCard"),
        FieldMapping("userWorldBloomChapterRankings[].rankings[].userCard", "Sekai.UserCard")
    }),
    ApiMapping("/event/{eventId}/ranking-border", new []
    {
        FieldMapping("borderRankings[].userCard", "Sekai.UserCard"),
        FieldMapping("userWorldBloomChapterRankingBorders[].borderRankings[].userCard", "Sekai.UserCard")
    }),
    // 6.4.0+: Nuverse moved the border endpoint under /user/{userId} (the old path is a 404).
    ApiMapping("/user/{userId}/event/{eventId}/ranking-border", new []
    {
        FieldMapping("borderRankings[].userCard", "Sekai.UserCard"),
        FieldMapping("userWorldBloomChapterRankingBorders[].borderRankings[].userCard", "Sekai.UserCard")
    })
};

var bundle = new JsonObject
{
    ["schemas"] = new JsonArray(schemas.Select(n => n.DeepClone()).ToArray()),
    ["master"] = master,
    ["api"] = api
};

// Link check: every name the bundle uses must be a schema it defines (the runtime
// registers each record under its qualified and its short name).
var defined = new HashSet<string>(StringComparer.Ordinal);
foreach (var schema in schemas)
{
    defined.Add(QualifiedName(schema));
    defined.Add(schema.AsObject()["name"]?.GetValue<string>() ?? "");
}
var unresolved = new SortedSet<string>(StringComparer.Ordinal);
foreach (var schema in schemas)
{
    CollectRefs(schema, unresolved, defined);
}
foreach (var (_, value) in master)
{
    var name = value!.GetValue<string>();
    if (!defined.Contains(name))
    {
        unresolved.Add(name);
    }
}
foreach (var mapping in api)
{
    foreach (var field in mapping!["fields"]!.AsArray())
    {
        var name = field!["schema"]!.GetValue<string>();
        if (!defined.Contains(name))
        {
            unresolved.Add(name);
        }
    }
}
if (unresolved.Count > 0)
{
    Console.Error.WriteLine($"{unresolved.Count} ref(s) name no schema in the bundle; their values pass through unrestored:");
    foreach (var name in unresolved)
    {
        Console.Error.WriteLine($"  {name}");
    }
    if (options.ResolveNestedRefs)
    {
        return 4;
    }
    Console.Error.WriteLine("(--resolve-nested-refs emits nested types under resolvable names; it changes the restored output of those values)");
}

var bundlePath = options.BundlePath;
var setDir = Path.GetDirectoryName(Path.GetFullPath(bundlePath))!;
Directory.CreateDirectory(setDir);
File.WriteAllText(bundlePath, bundle.ToJsonString(JsonOptions()) + Environment.NewLine);

// The runtime finds the bundle's digest under its set name, whatever the file is called.
var digests = new JsonObject();
foreach (var (file, path) in new[]
{
    ("master.avsc", Path.Combine(setDir, "master.avsc")),
    ("suite.avsc", Path.Combine(setDir, "suite.avsc")),
    ("nuverse_schema_bundle.json", bundlePath),
})
{
    if (File.Exists(path))
    {
        digests[file] = Convert.ToHexString(SHA256.HashData(File.ReadAllBytes(path))).ToLowerInvariant();
    }
}
var manifest = new JsonObject
{
    ["gameVersion"] = options.GameVersion,
    ["sourceRegion"] = options.SourceRegion,
    ["provenance"] = options.Provenance,
    ["sha256"] = digests,
    ["resolveNestedRefs"] = options.ResolveNestedRefs,
    ["masterKeyCollisions"] = collisions,
    ["unresolvedRefs"] = new JsonArray(unresolved.Select(n => (JsonNode)JsonValue.Create(n)!).ToArray())
};
if (options.SuiteMasterKeys)
{
    // The master keys taken from Sekai.SuiteMaster (in its field order), with their types.
    manifest["suiteMasterKeys"] = suiteAdded.DeepClone();
}
if (options.FieldAdditions != null)
{
    manifest["fieldAdditions"] = fieldAdditions;
}
var manifestPath = Path.Combine(setDir, "manifest.json");
File.WriteAllText(manifestPath, manifest.ToJsonString(JsonOptions()) + Environment.NewLine);

Console.WriteLine($"Wrote {bundlePath}");
Console.WriteLine($"Wrote {manifestPath} (sha256 of {digests.Count} file(s); copy master.avsc/suite.avsc in first, or rerun after)");
Console.WriteLine($"Schemas: {schemas.Length}");
Console.WriteLine($"Master mappings: {master.Count} ({collisions.Count} collision(s) decided"
    + (options.SuiteMasterKeys ? $", {suiteAdded.Count} from SuiteMaster)" : ")"));
Console.WriteLine($"API mappings: {api.Count}");
Console.WriteLine($"Unresolved refs: {unresolved.Count}");
return 0;

static void CollectRefs(JsonNode? node, SortedSet<string> unresolved, HashSet<string> defined)
{
    switch (node)
    {
        case JsonValue value when value.TryGetValue<string>(out var name):
            if (!IsPrimitive(name) && !defined.Contains(name))
            {
                unresolved.Add(name);
            }
            break;
        case JsonArray array:
            foreach (var item in array)
            {
                CollectRefs(item, unresolved, defined);
            }
            break;
        case JsonObject obj:
            var type = obj["type"];
            if (type is JsonValue t && t.TryGetValue<string>(out var kind))
            {
                switch (kind)
                {
                    case "record":
                        foreach (var field in obj["fields"]?.AsArray() ?? new JsonArray())
                        {
                            CollectRefs(field?["type"], unresolved, defined);
                        }
                        return;
                    case "array":
                        CollectRefs(obj["items"], unresolved, defined);
                        return;
                    case "map":
                        CollectRefs(obj["values"], unresolved, defined);
                        return;
                }
            }
            CollectRefs(type, unresolved, defined);
            break;
    }
}

static bool IsPrimitive(string name)
{
    return name is "null" or "boolean" or "int" or "long" or "float" or "double" or "bytes" or "string";
}

static IEnumerable<TypeDefinition> FlattenTypes(TypeDefinition type)
{
    yield return type;
    foreach (var nested in type.NestedTypes.SelectMany(FlattenTypes))
    {
        yield return nested;
    }
}

static bool HasMessagePackObject(TypeDefinition type)
{
    return type.CustomAttributes.Any(a => a.AttributeType.FullName == "MessagePack.MessagePackObjectAttribute");
}

static bool IsMasterType(TypeDefinition type)
{
    return type.FullName.StartsWith("Sekai.", StringComparison.Ordinal)
        && type.Name.StartsWith("Master", StringComparison.Ordinal);
}

static IEnumerable<string> MasterKeys(string name)
{
    var bare = name.StartsWith("Master", StringComparison.Ordinal) ? name["Master".Length..] : name;
    if (bare.EndsWith("Model", StringComparison.Ordinal) && bare.Length > "Model".Length)
    {
        bare = bare[..^"Model".Length];
    }
    if (string.IsNullOrEmpty(bare))
    {
        yield break;
    }

    var key = JsonNamingPolicy.CamelCase.ConvertName(bare)
        .Replace("2D", "2d", StringComparison.Ordinal)
        .Replace("3D", "3d", StringComparison.Ordinal);
    foreach (var candidate in MasterKeyCandidates(key))
    {
        yield return candidate;
    }
    foreach (var alias in SpecialMasterKeys(bare))
    {
        yield return alias;
    }
}

static IEnumerable<string> MasterKeyCandidates(string key)
{
    yield return key;

    if (key.EndsWith("y", StringComparison.Ordinal))
    {
        yield return key[..^1] + "ies";
    }
    else if (key.EndsWith("s", StringComparison.Ordinal))
    {
        yield return key;
        yield return key + "es";
    }
    else if (key.EndsWith("ch", StringComparison.Ordinal)
        || key.EndsWith("sh", StringComparison.Ordinal)
        || key.EndsWith("x", StringComparison.Ordinal))
    {
        yield return key + "es";
    }
    else
    {
        yield return key + "s";
    }
}

static IEnumerable<string> SpecialMasterKeys(string bareName)
{
    switch (bareName)
    {
        case "CustomProfileCollectionGacha":
            yield return "customProfileGachas";
            break;
        case "CustomProfileCollectionGachaBehavior":
            yield return "customProfileGachaBehaviors";
            break;
        case "CustomProfileCollectionGachaDetail":
            yield return "customProfileGachaDetails";
            break;
        case "Font":
            yield return "customProfileTextFonts";
            break;
        case "Resource":
            yield return "customProfileCollectionResources";
            yield return "customProfileEtcResources";
            yield return "customProfileGeneralBackgroundResources";
            yield return "customProfileMemberStandingPictureResources";
            yield return "customProfilePlayerInfoResources";
            yield return "customProfileShapeResources";
            yield return "customProfileStoryBackgroundResources";
            break;
        case "ResourceExcludeCard":
            yield return "customProfileMemberResourceExcludeCards";
            break;
        case "TextColor":
            yield return "customProfileTextColors";
            break;
    }
}

static JsonObject ApiMapping(string path, IEnumerable<JsonObject> fields)
{
    return new JsonObject
    {
        ["path"] = path,
        ["fields"] = new JsonArray(fields.Select(f => f.DeepClone()).ToArray())
    };
}

static JsonObject FieldMapping(string selector, string schema)
{
    return new JsonObject
    {
        ["selector"] = selector,
        ["schema"] = schema
    };
}

static string QualifiedName(JsonNode node)
{
    var obj = node.AsObject();
    var name = obj["name"]?.GetValue<string>() ?? "";
    var ns = obj["namespace"]?.GetValue<string>() ?? "";
    return string.IsNullOrEmpty(ns) ? name : $"{ns}.{name}";
}

static JsonSerializerOptions JsonOptions()
{
    return new JsonSerializerOptions
    {
        WriteIndented = true,
        Encoder = System.Text.Encodings.Web.JavaScriptEncoder.UnsafeRelaxedJsonEscaping
    };
}

sealed class SchemaGenerator
{
    private readonly Dictionary<string, TypeDefinition> _types;
    private readonly TypeNames _names;
    private readonly Dictionary<string, JsonObject> _schemas = new(StringComparer.Ordinal);
    private readonly HashSet<string> _visiting = new(StringComparer.Ordinal);

    public SchemaGenerator(Dictionary<string, TypeDefinition> types, TypeNames names)
    {
        _types = types;
        _names = names;
    }

    public IEnumerable<JsonObject> Schemas => _schemas.Values;

    public void Include(TypeDefinition type)
    {
        if (_schemas.ContainsKey(type.FullName) || !_visiting.Add(type.FullName))
        {
            return;
        }

        var schema = new JsonObject
        {
            ["type"] = "record",
            ["name"] = type.Name,
            ["namespace"] = _names.Namespace(type),
        };
        _schemas[type.FullName] = schema;

        var fields = new JsonArray();
        foreach (var field in MessagePackFields(type))
        {
            fields.Add(FieldSchema(field));
        }
        schema["fields"] = fields;
        _visiting.Remove(type.FullName);
    }

    private JsonObject FieldSchema(FieldDefinition field)
    {
        var key = MessagePackKey(field.CustomAttributes);
        var type = TypeSchema(field.FieldType, IsNullable(field));
        var obj = new JsonObject
        {
            ["name"] = JsonFieldName(field.Name),
            ["type"] = type
        };
        if (key.IntKey is { } intKey)
        {
            obj["msgpack_key"] = intKey;
        }
        else
        {
            obj["msgpack_key"] = key.StringKey ?? field.Name;
        }
        return obj;
    }

    private static string JsonFieldName(string name)
    {
        var trimmed = name.TrimStart('_');
        return string.IsNullOrEmpty(trimmed) ? name : JsonNamingPolicy.CamelCase.ConvertName(trimmed);
    }

    private JsonNode TypeSchema(TypeReference type, bool nullable)
    {
        var schema = NonNullableTypeSchema(type);
        if (!nullable)
        {
            return schema;
        }
        return new JsonArray("null", schema);
    }

    private JsonNode NonNullableTypeSchema(TypeReference type)
    {
        if (type is ArrayType arrayType)
        {
            return new JsonObject
            {
                ["type"] = "array",
                ["items"] = NonNullableTypeSchema(arrayType.ElementType)
            };
        }
        if (type is GenericInstanceType generic)
        {
            var fullName = generic.ElementType.FullName;
            if (fullName == "System.Nullable`1")
            {
                return TypeSchema(generic.GenericArguments[0], true);
            }
            if (fullName is "System.Collections.Generic.List`1"
                or "System.Collections.Generic.IList`1"
                or "System.Collections.Generic.IReadOnlyList`1"
                or "System.Collections.ObjectModel.ReadOnlyCollection`1")
            {
                return new JsonObject
                {
                    ["type"] = "array",
                    ["items"] = NonNullableTypeSchema(generic.GenericArguments[0])
                };
            }
            if (fullName is "System.Collections.Generic.Dictionary`2"
                or "System.Collections.Generic.IDictionary`2"
                or "System.Collections.Generic.IReadOnlyDictionary`2")
            {
                return new JsonObject
                {
                    ["type"] = "map",
                    ["values"] = NonNullableTypeSchema(generic.GenericArguments[1])
                };
            }
        }

        return type.FullName switch
        {
            "System.Boolean" => JsonValue.Create("boolean")!,
            "System.Byte" => JsonValue.Create("int")!,
            "System.SByte" => JsonValue.Create("int")!,
            "System.Int16" => JsonValue.Create("int")!,
            "System.UInt16" => JsonValue.Create("int")!,
            "System.Int32" => JsonValue.Create("int")!,
            "System.UInt32" => JsonValue.Create("long")!,
            "System.Int64" => JsonValue.Create("long")!,
            "System.UInt64" => JsonValue.Create("long")!,
            "System.Single" => JsonValue.Create("float")!,
            "System.Double" => JsonValue.Create("double")!,
            "System.String" => JsonValue.Create("string")!,
            "System.DateTime" => JsonValue.Create("long")!,
            _ => ReferenceType(type)
        };
    }

    private JsonNode ReferenceType(TypeReference type)
    {
        var resolved = Resolve(type);
        if (resolved != null && _types.ContainsKey(resolved.FullName))
        {
            Include(resolved);
            return JsonValue.Create(_names.RefName(resolved))!;
        }
        return JsonValue.Create("string")!;
    }

    private TypeDefinition? Resolve(TypeReference type)
    {
        try
        {
            return type.Resolve();
        }
        catch
        {
            return _types.GetValueOrDefault(type.FullName);
        }
    }

    internal static IEnumerable<FieldDefinition> MessagePackFields(TypeDefinition type)
    {
        return type.Fields
            .Where(f => !f.IsStatic)
            .Where(f => !HasAttribute(f.CustomAttributes, "MessagePack.IgnoreMemberAttribute"))
            .Select(f => new { Field = f, Key = MessagePackKey(f.CustomAttributes) })
            .Where(x => x.Key.HasKey)
            .OrderBy(x => x.Key.IntKey ?? int.MaxValue)
            .ThenBy(x => x.Key.StringKey ?? x.Field.Name, StringComparer.Ordinal)
            .Select(x => x.Field);
    }

    private static bool IsNullable(FieldDefinition field)
    {
        if (!field.FieldType.IsValueType)
        {
            return HasAttribute(field.CustomAttributes, "MessagePack.NullableAttribute")
                || HasAttribute(field.CustomAttributes, "JetBrains.Annotations.CanBeNullAttribute");
        }
        if (field.FieldType is GenericInstanceType generic && generic.ElementType.FullName == "System.Nullable`1")
        {
            return true;
        }
        return HasAttribute(field.CustomAttributes, "MessagePack.NullableAttribute")
            || HasAttribute(field.CustomAttributes, "JetBrains.Annotations.CanBeNullAttribute");
    }

    private static bool HasAttribute(IEnumerable<CustomAttribute> attributes, string fullName)
    {
        return attributes.Any(a => a.AttributeType.FullName == fullName);
    }

    internal static MsgpackKey MessagePackKey(IEnumerable<CustomAttribute> attributes)
    {
        var attr = attributes.FirstOrDefault(a => a.AttributeType.FullName == "MessagePack.KeyAttribute");
        if (attr == null || attr.ConstructorArguments.Count == 0)
        {
            return default;
        }
        var value = attr.ConstructorArguments[0].Value;
        return value switch
        {
            int i => new MsgpackKey(true, i, null),
            string s => new MsgpackKey(true, null, s),
            _ => default
        };
    }
}

readonly record struct MsgpackKey(bool HasKey, int? IntKey, string? StringKey);

/// How a type is named in the bundle. Legacy (the committed bundles): a record's
/// namespace is its namespace, or for a nested type the part of its full name before the
/// last '.', and a ref is the Cecil full name, which writes a nested type as
/// Outer/Inner, so refs to nested types never resolve. With resolveNested, a nested
/// type's namespace is its declaring type's qualified name and refs use the same
/// qualified name, so every ref resolves.
sealed class TypeNames
{
    private readonly bool _resolveNested;

    public TypeNames(bool resolveNested)
    {
        _resolveNested = resolveNested;
    }

    public string Namespace(TypeDefinition type)
    {
        if (_resolveNested && type.IsNested)
        {
            return RefName(type.DeclaringType);
        }
        if (!string.IsNullOrEmpty(type.Namespace))
        {
            return type.Namespace;
        }
        var idx = type.FullName.LastIndexOf('.');
        return idx > 0 ? type.FullName[..idx] : "";
    }

    public string RefName(TypeDefinition type)
    {
        if (_resolveNested && type.IsNested)
        {
            return $"{RefName(type.DeclaringType)}.{type.Name}";
        }
        return type.FullName;
    }
}

/// master_key_decisions.json: for every master key several master types yield, the type
/// it restores with and the exact candidate set the decision was made for.
sealed class MasterKeyDecisions
{
    private readonly Dictionary<string, (string Use, List<string> Candidates)> _decisions;
    private readonly HashSet<string> _used = new(StringComparer.Ordinal);

    private MasterKeyDecisions(Dictionary<string, (string, List<string>)> decisions)
    {
        _decisions = decisions;
    }

    public static MasterKeyDecisions Load(string path)
    {
        var root = JsonNode.Parse(File.ReadAllText(path))!.AsObject();
        var decisions = new Dictionary<string, (string, List<string>)>(StringComparer.Ordinal);
        foreach (var (key, value) in root["decisions"]!.AsObject())
        {
            var use = value!["use"]!.GetValue<string>();
            var candidates = value["candidates"]!.AsArray()
                .Select(c => c!.GetValue<string>())
                .OrderBy(c => c, StringComparer.Ordinal)
                .ToList();
            decisions[key] = (use, candidates);
        }
        return new MasterKeyDecisions(decisions);
    }

    /// The type `key` restores with, or null (and why) when no decision matches `types`
    /// (sorted ordinal) exactly.
    public string? Resolve(string key, List<string> types, out string? problem)
    {
        problem = null;
        if (!_decisions.TryGetValue(key, out var decision))
        {
            problem = $"{key}: no decision among {string.Join(", ", types)}";
            return null;
        }
        _used.Add(key);
        if (!decision.Candidates.SequenceEqual(types, StringComparer.Ordinal))
        {
            problem = $"{key}: decided among {string.Join(", ", decision.Candidates)} but the DLL has {string.Join(", ", types)}";
            return null;
        }
        if (!types.Contains(decision.Use, StringComparer.Ordinal))
        {
            problem = $"{key}: decision {decision.Use} is not a candidate";
            return null;
        }
        return decision.Use;
    }

    /// Decisions no collision of this DLL used (stale, or for another version).
    public IEnumerable<string> Unused()
    {
        return _decisions.Keys.Where(k => !_used.Contains(k)).OrderBy(k => k, StringComparer.Ordinal);
    }
}

sealed class Options
{
    public const string Usage =
        "usage: nuverse_schema_generator <DummyDll dir> <output dir | bundle .json> "
        + "--game-version <x.y.z> --source-region <cn|tw|kr> --decisions <master_key_decisions.json> "
        + "[--provenance <text>] [--resolve-nested-refs] [--allow-undecided-collisions] [--suite-master-keys] "
        + "[--field-additions <field_additions.json>]";

    public string DummyDll { get; private init; } = "";
    public string BundlePath { get; private init; } = "";
    public string GameVersion { get; private init; } = "";
    public string SourceRegion { get; private init; } = "";
    public string Decisions { get; private init; } = "";
    public string Provenance { get; private init; } = "";
    public bool ResolveNestedRefs { get; private init; }
    public bool AllowUndecidedCollisions { get; private init; }
    public bool SuiteMasterKeys { get; private init; }
    public string? FieldAdditions { get; private init; }

    public static Options? Parse(string[] args)
    {
        var positional = new List<string>();
        var values = new Dictionary<string, string>(StringComparer.Ordinal);
        var flags = new HashSet<string>(StringComparer.Ordinal);
        for (var i = 0; i < args.Length; i++)
        {
            switch (args[i])
            {
                case "--game-version" or "--source-region" or "--decisions" or "--provenance" or "--field-additions":
                    // A missing value (the next option, or nothing) is a usage error.
                    if (i + 1 >= args.Length || args[i + 1].StartsWith("--", StringComparison.Ordinal))
                    {
                        return null;
                    }
                    values[args[i]] = args[++i];
                    break;
                case "--resolve-nested-refs" or "--allow-undecided-collisions" or "--suite-master-keys":
                    flags.Add(args[i]);
                    break;
                default:
                    if (args[i].StartsWith("--", StringComparison.Ordinal))
                    {
                        return null;
                    }
                    positional.Add(args[i]);
                    break;
            }
        }
        if (positional.Count != 2
            || !values.TryGetValue("--game-version", out var gameVersion)
            || !values.TryGetValue("--source-region", out var sourceRegion)
            || !values.TryGetValue("--decisions", out var decisions))
        {
            return null;
        }
        // The runtime selects a set by the major.minor of its gameVersion.
        if (!System.Text.RegularExpressions.Regex.IsMatch(gameVersion, @"^\d+\.\d+(\.\d+)*$")
            || sourceRegion is not ("cn" or "tw" or "kr"))
        {
            return null;
        }
        var output = positional[1];
        var bundlePath = output.EndsWith(".json", StringComparison.OrdinalIgnoreCase)
            ? output
            : Path.Combine(output, "nuverse_schema_bundle.json");
        // The manifest is written next to the bundle under this name.
        if (Path.GetFileName(bundlePath).Equals("manifest.json", StringComparison.OrdinalIgnoreCase))
        {
            return null;
        }
        return new Options
        {
            DummyDll = positional[0],
            BundlePath = bundlePath,
            GameVersion = gameVersion,
            SourceRegion = sourceRegion,
            Decisions = decisions,
            Provenance = values.GetValueOrDefault("--provenance", $"{sourceRegion} {gameVersion} DummyDll"),
            ResolveNestedRefs = flags.Contains("--resolve-nested-refs"),
            AllowUndecidedCollisions = flags.Contains("--allow-undecided-collisions"),
            SuiteMasterKeys = flags.Contains("--suite-master-keys"),
            FieldAdditions = values.GetValueOrDefault("--field-additions"),
        };
    }
}
