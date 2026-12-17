# Vector and hash table ownership

## Growth

The linked Coil `vector_capacity` planner runs only when a buffer lacks
space. Its inputs are the current physical capacity and a request. Zero
requests the next push into a full word vector. A negative request gives
the required byte capacity by magnitude. A positive request counts words,
lane words or single-precision elements. The host checks the resulting
extent and uses exact reservation on the original typed allocator. The
length and owner counts stay unchanged during preparation. Indexed
writes that fit the current storage do not call the growth planner.

The half-load threshold in `container_limits.coil` applies to occupied
cells, including tombstones. The build checks compatibility with archived
images and supplies the same guard to the host, native and Wasm emitters.
When growth is due, `map_capacity` uses live entries to choose a capacity.
A map table can rebuild in place of growth after deletions. A legacy
key index may shrink when compacted. The host validates power-of-two
capacity, slot encoding and target width and rebuilds the integer cells.

The table holds no managed owners. The standard library keeps keys and
values in separate vectors. In `collections/map.coil`, removing a key
marks its slot dead. The key and value stay in the old vectors until
compaction or clear. Compaction copies live entries in order, replaces
both vectors and renumbers the index. Retiring edges at tombstone
creation would change destructor timing.

## Element ownership

The machine build checks all rows of `tagged_transfer.coil`. Each
admitted old and new occurrence has exactly one disposition. A carry
requires a certified identity match. The host resolves the actual word
kind, active tag, niche bits and local or published slot membership.

* A sorted before/after census compares the least remaining address in
  either stream. One occurrence from each matching side enters the
  table. Equal occurrences carry, including repeated owners. A removed
  occurrence goes to normal pending release. An added one is retained.
* A lane snapshot preserves old-batch retirement before new-batch
  acquisition. It cannot certify a carry across the mutation. Empty
  batches have no work. A two-word array with an empty installed
  pointer mask needs no ownership snapshot.
* A validated tuple prepares incoming and outgoing lanes before
  publication. A boxed or dynamic word already published under a host
  operation uses the same table and retains before retiring. Only a
  live local owner can carry on that path. Shared counts still use the
  atomic host primitives. Constructing a box and validating its actual
  nested layout remain separate from accounting for its outer edge.
* A new slot owns each active pointer occurrence. A pure append has
  no displaced owner. The host uses the actual lane mask and element
  kind to enumerate those occurrences. A local uniform fill can acquire
  them together after reserving storage.
* Release checks only adjacent runs. Coil sets the singleton lookahead
  and limits bulk decrements to the nonterminal prefix. The ordered
  walk handles the rest in place. Terminal owners still go through
  normal release and callback processing.

The backing allocation carries its supplying pool through resize,
handoff and destruction. When no driver is bound, a buffer can have
system allocator provenance. The host must retain that provenance on
resize and free. A linked planner needs no new archive fields or
program strategy slots.
