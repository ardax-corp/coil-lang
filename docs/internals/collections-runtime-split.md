# Collections: runtime vs userland

Implementation of `HashMap`, `HashSet`, `List`, and `TreeMap` in the standard library.

## Already in the runtime / compiler

| Primitive | Role for collections |
|-----------|----------------------|
| `Hash` / `Eq` / `Ord` traits | Key constraints (`hash()`, `==`, `<` / `>`) |
| `Vec<T>`, `xs.push(v)`, `xs.len()` | Buckets, chains, growable storage |
| Classes + field mutation | Mutable map / list / set handles |
| Recursive enums | Persistent trees / functional lists |
| Bit ops (`&`, `<<`) and `%` | Bucket index from hash |
| `HostInvoke` | Calls to the key index and map table primitives |
| Recursion | Recursive tree / list walks, up to the stack limit |

**Do not add** map/set/list MIR ops or a heap `Object::HashMap`. That would be benchmark-shaped surface area.

The [key index](key-index.md) probes tables stored in ordinary `Vec<int>`
values. Keys and payloads stay in userland vectors. The native backend
can lower [map table operations](native.md#map-table-ops) in place.
Other engines implement the same host calls.

## Userland (coil-stdlib)

| Type | Module | Representation |
|------|--------|----------------|
| `KeyIndex<K>` | `collections::index` | Map table `ix: Vec<int>` and keys by slot in `Vec<K>` |
| `HashMap<K,V>` | `collections::map` | `ix`, `keys`, `vals` in that order, as required by `key_index::map_put` |
| `HashSet<T>` | `collections::set` | `KeyIndex<T>` wrapper |
| `List<T>` | `collections::list` | Mutable singly-linked `Node` class (`Option<Node<T>>`) |
| `TreeMap<K,V>` | `collections::tree` | Mutable BST via parallel Vecs + child indices |

Constrained ops (`insert` / `get_or` / …) are **inherent methods** on
`impl HashMap<K: Eq + Hash, V>` (and the Ord analogues for `TreeMap`). **Rule:**
type-tied operations should be methods, not free functions — the compiler
applies `impl` type-param bounds to method schemes and emits dictionary
arguments on inherent method calls (same ABI as free generics). Free generic
functions may return `Option<T>` (#884).
Ground `Option` / `Result` values use niche, two-slot, or boxed `ObjEnum` by
shape (COI-92) — not a single boxed ABI.

**`Option` field match:** `match` copies the field (GC pointer / immediate). Nested `match` on the same `Option` field is valid and does not empty the field — no write-back. See COI-77 and [Enums and Match](https://github.com/ardax-corp/coil-website/blob/main/src/content/docs/manual/tutorial/05-enums-and-match.md).

## Current restrictions

Use `Vec<Option<int>>` for growable storage or `[Option<int>; 3]` for
three elements. A [bare `[T]` annotation](../../tests/collections/compile_fail/dynamic_array_type.coil)
is E0119. A [fixed array cannot grow](../../tests/collections/compile_fail/fixed_array_push.coil)
(E0412). Both rules apply regardless of the nesting of the element type.

Use an iterative walk for a deep list or an unbalanced tree when recursion
would exhaust the stack. The [stdlib implementations](https://github.com/ardax-corp/coil-stdlib/tree/main/src/collections)
are the reference for constructors and container layout.

## API shape

```coil
use collections::map::HashMap;
use collections::list::List;
use collections::tree::TreeMap;
use tests::assert;

test("collection methods") {
    let m: HashMap<int, string> = HashMap::new();
    m.insert(1, "a");
    assert!(m.get_or(1, "?") == "a");

    let xs: List<int> = List::new();
    xs.push_front(1);
    assert!(xs.len() == 1);

    let t: TreeMap<int, int> = TreeMap::new();
    t.insert(2, 20);
    assert!(t.get_or(2, 0) == 20);
}
```

Existing `collections::{sort, reverse, collect_ints, …}` stays in
[coil-stdlib](https://github.com/ardax-corp/coil-stdlib) (`src/collections.coil`).
For `VecDeque`, `BitSet`, `windows` / `partition` / `sort_by`, see that
package’s [modules.md](https://github.com/ardax-corp/coil-stdlib/blob/main/docs/modules.md)
— do not duplicate the API list here.
