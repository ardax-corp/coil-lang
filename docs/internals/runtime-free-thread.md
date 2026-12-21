# Experimental runtime-free thread package

From a checkout with the standard library available, use a native Linux
x86-64 GNU toolchain and run the following commands.

```sh
cargo build --locked -p coil
cp tests/runtime_free.coil.in /tmp/thread.coil
COIL_RT_LIB=/missing.a target/debug/coil package --allow-libc --runtime-free /tmp/thread.coil -o /tmp/thread
python3 - <<'PY'
import subprocess, tempfile
data = bytes(range(256)) * 4
with tempfile.TemporaryDirectory() as cwd:
    out = subprocess.check_output(['/tmp/thread'], input=data, cwd=cwd, env={}, timeout=30)
assert out == bytes((b ^ 37) & 127 for b in data)
PY
nm -u /tmp/thread
readelf -d /tmp/thread
strace -f -e trace=clone,clone3,futex,exit,exit_group /tmp/thread </dev/null >/dev/null
```

The executable uses the platform C startup, standard I/O and OS threads.
The compiler uses Rust and the existing Cranelift target ISA and calling
convention. To capture a GNU link map, set `CC` to an executable wrapper
that runs `exec cc "$@" -Wl,-Map,/tmp/thread.map`. There should be no
runtime archive, Rust startup, Coil driver or bootstrap service in this
link. Omitting `--runtime-free` selects the usual package path.

## Accepted program

The compiler checks unoptimized typed MIR, so even equivalent rewrites
can be refused. For a helper containing a panic edge and called with
integer literals, the compiler uses its existing sparse conditional
constant propagation pass. Every subsequent call must agree on the
specialized arguments. A remaining panic edge or conflicting arguments
rejects the package before linking.

In a parameterless main, match a direct
`spawn(named_worker, scalar_expression)`. The worker takes and returns
an int. It can use constants, bitwise AND, OR, XOR and wrapping add,
subtract and multiply in a single block. Main can use those operations,
scalar comparisons, branches and loops. The only optional imports are
C getchar and putchar (with `--allow-libc`). C stream conventions apply.

Each successful spawn introduces an independent handle. Exactly one
join must consume it on each path before return or a loop back edge.
All incoming edges at a merge must agree on the set of live handles.
In particular, if a second spawn fails, the first handle still needs a
join. See `tests/runtime_free_handles.coil.in` for two workers joined in
both orders. Match results without inspecting error payloads.

Each adapter record has a worker and a caller reference. Creation failure
releases the unshared record immediately. Successful join publishes the
full result to the caller. A wait failure skips the read and releases
only the caller reference. The worker can finish safely. Win32 closes the
handle once after the wait attempt. A genuine invalid OS handle or failed
POSIX join may leave OS resources unrecoverable. No detached fallback is
attempted. Linux fault tests hold a worker through an injected wait error
and explicitly reap that test thread after checking the remaining reference.

There is no managed heap, panic handling, dynamic FFI, handle aliasing,
closure capture, shared spawn, detach, pool, embedding or worker-count
control. Unsupported MIR and unresolved externs fail before the SDK
driver runs. No hosted fallback exists.

## SDK selection

Host builds use `CC` or `cc`. A driver named by `CC_<triple>` (replace
hyphens with underscores) takes precedence and is required for cross
builds. Set it to an executable path, with any SDK flags inside a wrapper.
A runtime link kit alone lacks the target C headers for this adapter.

* Linux x86-64 GNU uses pthreads with `-pthread`.
* Intel and Apple Silicon macOS use pthreads from libSystem.
* Windows x86-64 GNU uses CreateThread, WaitForSingleObject and CloseHandle.
  Use a MinGW driver without an implicit winpthreads dependency.
* MSVC, Windows ARM64, Linux ARM64, musl and WASI are outside this profile.

Cross-linking alone does not establish native thread behavior.

## Native smoke check

From the checkout root, run the same test as the draft PR with the
directory containing the host CLI and your matching standard library.

```sh
python3 scripts/runtime_free_smoke.py target/release .deps/coil-stdlib/src
```

This packages the three fixtures with an absent runtime archive, audits
symbols and dependencies and executes each program with an empty
environment. The wide fixture compares all 64 bits after join, including
the signed extremes and 0x100000103. Its low DWORD is the Windows
STILL_ACTIVE value. The Win32 callback stores the result separately and
returns zero. DEF must produce YYY and rotated EFD must produce NNN.

## Native CLI text subset

The same four targets support a second closed profile for a match on
`env::args()` with string workers. The Unix adapter checks UTF-8 for all
arguments including argv[0] using C.UTF-8 on GNU Linux and en_US.UTF-8
on macOS. Windows GNU uses the wide CRT entry and WideCharToMultiByte
with strict validation. Converted arguments have process lifetime.
Invalid input or an unavailable locale exits 65. The hosted path can
replace invalid bytes. An out-of-bounds argv index exits 1 without a managed
panic. Use an explicit length check. The usual capability grant is
required for `env::exit`.

Arguments and NUL-free literals are immutable process-lifetime views.
The supported operations are indexing, argument count, equality,
selection between borrowed strings and direct helper calls. A named worker returns the concatenation
of its input with one literal in either order.

The worker returns an owned, terminated string. A successful join
transfers ownership to a single consumer, such as a discarded
`write(stdout(), to_bytes(text))`. A failed wait leaves cleanup to the
last job reference. The compiler checks the match edges, use counts
and handle flow before linking. Reusing the result, retaining its
buffer or mixing string and integer jobs is outside this subset.

The private Coil helpers use the existing `system_alloc` and
`system_free` bodies (Unix libc or Windows process heap) for strings and output buffers. An allocation
failure in the worker takes the join error arm. A failed output
allocation skips that discarded write. Like `stream_stdout`, the adapter duplicates stdout and sets
nonblocking mode only on Unix. Windows uses WriteFile on the duplicate
and retains blocking anonymous pipe semantics. The comparison covers
redirected bytes, excluding interactive console rendering. Each write
may be short. There is no readiness loop or automatic retry.

### Reproduce the comparison

Use Spool at `3b19c4041f6878cba18a96b9eea3d4ea518e594e` and the stdlib
at its lockfile revision `597d093c9d316048b9e3587e828ef391006555b1`.
Run from the Coil checkout with a native C driver and the Rust host
toolchain. On Windows use the GNU host with gcc and objcopy in PATH.
The test CC driver uses llvm-objcopy on Unix. It renames only the two
allocation imports in a second object to inject failures. The CLI
comparison and dependency audits run on the original executable.

```sh
rustup component add llvm-tools-preview
cargo build --locked -p coil -p coil-rt
python3 scripts/runtime_free_cli.py target/debug ../coil-stdlib/src ../spool/src
```

The CLI imports Spool's version module, passes the version or another
argument through a real worker, prints the result and uses exit 64 for
wrong arity. The script compares normal AOT and runtime-free builds in
an empty environment, checks the executable imports and exercises
ownership failures with test-only wrappers. Windows uses a 24,000-byte
argument within the command-line limit and drains its blocking pipe.
Unix also compares short writes to an undrained pipe with a 96 KiB
argument.

Full Spool remains outside the profile. Its pinned build uses four
static initializers, two startup calls and nine TLS imports. Its
dispatcher also uses managed collections, tasks, finalizers, file and
network I/O, environment access and process control. Even its general
terminal output loop uses `write_from` and `wait_writable`. The native link accepts the TLS archive. Closed startup registrations and
the initial tables and empty vectors are supported. The argument split and
append helper can carry vectors of literals and argument strings across
loop iterations. The entire dispatcher still has to pass eligibility.

## Spool-managed application gate

Use a matching release CLI and runtime, the stdlib checkout at
`597d093c9d316048b9e3587e828ef391006555b1`, and the standalone host
Spool binary from `3b19c4041f6878cba18a96b9eea3d4ea518e594e`. The
script verifies the per-host asset digest before execution. An edge
replacement will fail this check. The executable path may point to a
saved copy of the pinned asset.

```sh
cargo build --release --locked -p coil -p coil-rt
python3 scripts/runtime_free_spool.py target/release ../coil-stdlib /path/to/spool
```

The gate creates a disposable project and home with scripts disabled,
copies the pinned stdlib and a sibling path library, and runs
`spool install`. It captures `spool flags --json --for build --native`
and replays both argument arrays verbatim from the returned project
root. Both direct builds disable the build cache. The strict replay adds
`--runtime-free` and points the runtime archive override at a missing
file. The hosted Spool tool and the ordinary `spool build --native`
control still use their respective runtimes.

A test compiler driver adds a link map and saves the exact linker inputs
and output for comparison before the packaging directory disappears.
The gate checks the map, imports and symbols, then runs all three apps
outside the project with an empty environment. The path library supplies
the worker and version. A second strict build changes only its prefix
to prove the dependency contributes to the executable.

## Direct calls and application data

A parameterless main can run without starting a worker. The text profile
also admits direct calls with a single return and an acyclic call graph
(up to 64 nested helpers). Each function must have one consistent set
of parameter and result representations. Integer arithmetic checks
overflow and division errors. These errors and invalid indices end
the process with status 1. Single-threaded checked reads from borrowed
NUL-free strings preserve the compiler's byte test. The Coil byte provider
returns -1 outside the UTF-8 byte range. The original explicit panic edge
prints the hosted first line with its source location and exits through
the active text and vector cleanup chain. No backtrace, catches, general
panic unwinding or checks across live finalizer owners are supported.

A `defer` runs on the normal exits of its frame only. The compiler inlines
it there, reading a `defer use (x)` capture as the value itself, and
accepts the frame when each call in it reaches a verified body. Strict
code has no unwind pads: a failed allocation or check, an arithmetic error
and a panic edge end the process through `rf_exit`, and a foreign call
cannot unwind Coil frames. The hosted build prints such a panic and runs
the defers; the strict one exits with status 1 without them. A frame with
its own explicit panic edge is still refused.

The strict backend consumes typed MIR before the managed backend's
reference-count pass. It borrows arguments, literals and read-only
one- and two-lane raw tables restored from the compiler snapshot. Only length
and checked scalar or pair reads are supported on the tables. A concatenation
produces a unique allocation. An owned string must have one use in the
same block, including transfer to a caller. Calls can borrow an owned
argument only if the result cannot alias it. The compiler inserts drops
after the call or concatenation. Unsupported ownership flows, escaping owners and
cleanup pads are rejected before linking.

For directly linked declarations the package command uses the existing
native resolution, static archives, supported shared libraries and
link arguments in their usual order. The text profile accepts fixed
Coil int and selected pointer parameters with int, bool, int32,
uint32 and void results. General runtime conversions,
varargs, callbacks and dynamic symbol lookup are unavailable. Supplied
libraries and additional linker arguments are trusted build inputs.
Inspect the resulting link map when adding third-party libraries.

To test a package using Spool's cli dependency, check out coil-cli at
`b1f3e28841c0638cbce72f1c7a1d7f71630bbb20` and use the same inputs as
the Spool gate above.

```sh
python3 scripts/runtime_free_apps.py target/release ../coil-stdlib /path/to/spool ../coil-cli
```

The app calls the dependency's width function on arbitrary input and
exercises UTF-8 decoding and both Unicode range tables. Immutable
byte views borrow the text and carry their length into callees. The second check links a C archive and an additional
object, then verifies a managed signature is refused before invoking CC.

## Startup and native resource cleanup

Strict packaging resolves compiler-generated finalizer registrations
statically. A unique early-drop class containing one integer can stay
in a scalar when all uses, releases and control flow are known. The
compiler calls the original Coil drop method at each normal release,
including early returns, in MIR order. The four-host app gate compares
the drop trace with hosted execution. There is no heap finalizer queue
or panic unwinder. Owning frames reject potentially trapping operations
and fallible callees. Direct native imports must return normally and
must never retain borrowed pointers.

Native inputs can include borrowed strings and immutable bytes, a
zero-initialized single-element byte, uint32 or uint64 output vector,
and a literal read-only C record containing fixed integer fields and
null empty lists. Record offsets come from the existing target layout.
Nested nonempty arrays, general mutable records, callbacks and ownership
transfer across the ABI remain unsupported.

### Static ownership in counting mode

The strict backend can scalar-replace a single exclusive static vector
of fresh linear one-field owners. The vector must start empty. Its
constructor can read arguments, produce output and return an empty
vector or exit before main. A panic or cleanup pad in the initializer
is rejected before linking. The vector cannot be shared with workers.

All pushes and replacements must be in the entry block of main, with
constant in-range indices. The compiler tracks which element each
read observes. There is no vector allocation when no identity, address
or capacity can be observed. On a normal return, replaced elements are
due in replacement order, followed by the still-live elements in reverse
construction order. The same ownership check and Coil drop methods as
for local owners run at those release points. This specialization does
not implement general heap traversal, aliasing, branch-dependent growth
or unwind.

The strict backend also recognizes constructors of fresh, drop-free
groups of empty vectors when only lengths are observed. Internal index
tables remain opaque. The compiler does not execute user code through
the compile-time interpreter to obtain these results. The argument
view accepts a pure empty-vector fallback, including at a loop header.

Scalar startup accepts literal and restored words. Boolean and integer
slots can be read and changed through helpers. Literal text and tables
of NUL-free strings are read-only. The compiler validates each table
element before emitting the literal indices.
Floating-point constants can be present in startup, but the word emitter
still rejects floating-point operations.

For local Vec<string> values, a stack view owns a prefix of a counted
block. The private Coil provider in `views.coil` grows through the target
byte allocator, copying before a write would affect a longer prefix.
Incoming phi values are captured before assignments. A mutating helper
writes through its caller's place. Returned vectors transfer into a
caller-owned slot before the callee releases its views. Each frame has at
most 1024 view slots. Allocation failure exits 1 and releases active
views. Vectors passed to helpers must contain process-lifetime strings.
A local vector can also take ownership of concatenations. The backing
block retains a chain of string owners and can share a prefix on growth.
Each link releases its string once when the last reference goes away.
The compiler checks all aliases including loop back edges. Reads of
these elements must feed immediate discarded output. Passing one to a
helper or returning the vector, sharing with a worker and general object
elements are unsupported. A direct two-lane result can carry a successful
integer or borrowed error string with an immediate tag test. These
private Coil calls use the hosted backend's `impl_signature` and the same
Cranelift function declaration for definitions and callers. Cranelift
places both result words according to the target. No C out-parameter or
driver call is needed for the tag. The separate borrowed native
out-pointer operation still uses a real addressable slot.

An immediately returned optional object with exactly two initialized
integer fields and no drop method can cross a direct call as two words
and a presence flag. This follows the MIR wide-return convention. The
caller may test presence or read fields on the unique successful edge.
It cannot retain the object or expose its identity. The packaged span
test exercises both paths through the standard library's string search.
An optional pair of owned strings requires separate transfer and cleanup
support and is rejected before linking.

Run the app gate above for output, failure status, cleanup order,
unsupported writes and link checks. The strict builds always point the
runtime override at an absent archive.

### Optional Linux x86-64 GNU integration test

Use clean source checkouts and build the native archive using coil-tls's
own prelink script. The test checks these source revisions.

| Input | Commit |
| --- | --- |
| TLS stdlib | 597d093c9d316048b9e3587e828ef391006555b1 |
| coil-tls | ed7b96c76730b504c04588e77ab0d32670345359 |
| Graphics stdlib | 81bb4710d9eba48fe45842d633ffabc20c96e8e7 |
| coil-sdl | b652f90bbc810ee017bc15e71e3bb928a199dec4 |
| coil-vulkan | 8cebdbdd32e3447e1941fe9a577126ee27975576 |

Supply SDL 3.4.22 and Vulkan loader library directories with linker
symlinks, a working Vulkan driver, OpenSSL, Python 3 and GNU binutils.
A software Vulkan driver works. The test prints library hashes for
comparison across builds.

```sh
cargo build --locked --release -p coil -p coil-rt
python3 scripts/runtime_free_libraries.py target/release \
  ../tls-stdlib ../coil-tls /path/to/libtls.a \
  ../graphics-stdlib ../coil-sdl ../coil-vulkan /path/to/sdl/lib /path/to/vulkan/lib
```

The TLS case trusts an ephemeral local CA, exchanges bytes over a
verified localhost connection and checks close notification and one
real session free on success and on unexpected application data.
The test passes an already connected socket to isolate the binding.
It checks the strict link map for the TLS object and excludes the
Coil runtime. Defined Rust symbols must be present in the supplied
archive. The C-only gate still excludes Rust symbols. Graphics checks
cover SDL initialization with flags zero, version and shutdown, Vulkan
version enumeration and instance creation and destruction. They do
not exercise video, surfaces, audio or rendering.

### Synchronous terminal output

On single-threaded Unix packages, standard output and standard error can
flow through a helper into a checked write from an immutable byte view.
Only an immediate result match discarding the error payload is eligible.
The Coil loop controls offsets, retries and termination. The adapter
duplicates the descriptor for each write and polls for writability.
These writers inherit SIGPIPE as the hosted executable does. When the
caller ignores SIGPIPE, active string arguments and vector views are
released on explicit exit. The CLI gate uses the pinned Spool terminal
module, including long writes and both closed-pipe dispositions. Windows
still rejects this additional stream shape. The portable Windows CLI
job does not test retrying terminal output. Before enabling that path,
run the same long redirected output, stderr and closed-pipe tests on a
native Windows runner, checking handle and allocation balance on failure.

### Managed split results and shared float storage

A checked byte slice uses the shared Coil offset clamp. Strict code copies
each UTF-8 range to an owning string before its source can disappear.
Optional text pairs use two native result words plus the existing presence
flag. Each word has a caller-owned cleanup slot, replaced on the next call
and drained on normal or explicit exit. Escaping stores and loop-carried
slice borrows are rejected. This does not provide general unwinding.

A bounded, fresh module-static shared float buffer with proven direct
accesses can use distinct process-lifetime atomic storage. Its aliases
address the same cells. No heap handle or destructor is emitted. Unknown
bounds, escaping handles, rebinding and custom cleanup are unsupported.

### Argument parser

The strict capture uses the existing MIR concat lowering for literal text
interleaved with exactly matching string conversions. Numeric formats,
escapes and unknown conversions still use the general Coil byte renderer,
which strict packaging cannot yet lower. Normal captures are unchanged.

A helper returning a vector of strings or a text error can transfer the
success view into a caller slot or hand off one owning tagged allocation
on error. The caller must match immediately or propagate the owner on
a checked error edge. The CLI check runs Spool's pinned argument parser,
positional filtering, last-option selection and argument-count errors.
The package manager itself still requires additional runtime services.

### Returned string vectors

On a two-way merge into a vector push, a checked slice transfers its
allocation. The other edge copies a static literal only if selected. The
existing Coil vector code adopts each owner and releases it when the last
view closes. A helper may consume a temporary source only when its result
has independent storage. A push of a borrowed source disables that proof.

Aliases across loop merges are checked to a fixed point. A caller can
pass a managed vector to a read-only helper. Returning one of its rows
requires copying the bytes before closing the view. A loop that selects
the last matching text can reuse a single cleanup slot when its previous
value is used only by the merge, clear and return. Other escaping borrows
still reject. Literal byte lengths can specialize dispatch through MIR
constant propagation. Cached specializations must agree at each call.

### Static atomic words

Fresh module-static atomic words with constant initial values use distinct
process-lifetime cells. The hosted and strict paths share Cranelift's
atomic load, store, add, exchange and compare-exchange instructions.
The strict path accepts only validated direct operations and rejects
escaping cell handles. Fixed-size float buffers can also use capacities
proven constant by the existing MIR pass and a pure forwarding constructor.
The aggregate storage limit remains 65,536 float words. There is no
allocation to unwind for these static cells. User-defined drops, dynamic
capacity and escaping buffer handles remain unsupported here.

### Process strings and checked path queries

Single-threaded strict text packages can match `env::cwd` and
`env::var` when the error payload is ignored. The variable read still
requires `--allow-env`. Unix cwd replaces malformed UTF-8 subsequences,
whereas a non-Unicode variable takes the error branch. Windows uses
the wide APIs and converts from UTF-16 with the corresponding policy.
The adapter releases its OS scratch space after copying into Coil storage.

A checked helper may return both arms of a string result by ownership.
Only aligned owning allocations carry a low-bit tag. Immediate forwarding
preserves the tag, matching consumes it and an ignored string error drops
its owner. If one branch returns borrowed text and another returns an
allocation, the selected borrowed branch makes a copy before frame exit.
This also lets a caller release a temporary path after a helper returns an
independently owned error.

On Unix, `--allow-read` enables checked Boolean matches on `exists`,
`is_file`, `is_dir` and `is_symlink`. `--allow-write` enables the checked
unit match on `create_dir_all`. The Coil helper tries the path first and
uses a private copy for missing prefixes. The OS resolves symlinks and
parent components. Typed host error inspection, Windows filesystem
queries and environment mutation remain outside this profile.
Run `scripts/runtime_free_cli.py` with the CLI directory, matching
stdlib source and pinned Spool source to compare the supported paths.

### Contract checks and file writes

Strict MIR capture preserves the contract level selected by the user or
the original optimization level. A checked text result stays owned until
the postcondition succeeds. On a terminal literal contract failure the
adapter reports the source location and releases watched storage. General
exception unwinding remains unsupported.

On Unix a scoped writer may open a file in write or append mode and pass
the sole descriptor to synchronous helpers. The stdlib MIR still retries
partial writes and waits for readiness. Each successful open must reach a
single close on every return path. The caller may forward the result or
match success and failure while ignoring the payload. A scoped reader uses
the same descriptor boundary and the stdlib read loop. Its unique byte
vector can be consumed by a writer or converted into owned UTF-8 text.
Binary data preserves embedded zeros. Invalid UTF-8 takes the error arm.
This profile still represents text as C strings, so a valid text file
containing a zero byte terminates with status 65. Use binary reads for
arbitrary bytes. Retaining streams and inspecting returned I/O errors
or write counts remain unsupported.

### Fallible constructors

A fresh one-integer record without a destructor can be returned on
success. A fresh error record with a payload-free enum and a text field
can be returned directly or forwarded to a unit-result caller. The
private wide result carries the scalar, an owned message on failure,
and a failure bit. Only the message field can be inspected on failure.
Object identity, general class mutation and user destructors are outside
this representation.

### Sequential channels

A static channel can carry a fresh record containing two integers and
a reference to a static or freshly allocated float buffer. The endpoint pair stays local.
A Coil FIFO owns one node per successful send. The static buffer lives
longer than every node, so sending its identity preserves shared changes
without an additional reference count. A dynamic buffer with a proven constant length up to 1,048,576 samples
uses the existing reference-counted view backing. Sending retains the block
only after the queue node allocation succeeds. Receiving adopts it into
a frame slot. A repeated send shares changes across both deliveries.
Draining releases pending references. Indexed operations on these channel
buffers check the actual length and preserve the prelude panic location. Receiving transfers the fields into
local values before subsequent operations can reuse the receive area.
Closing prevents new sends and preserves queued data. Normal return and
controlled exit drain pending nodes.

Both hosted receive paths and the sequential adapter use the same Coil
decision for a nonempty, empty or disconnected queue. Hosted polling runs
under the existing lock and retains scheduler parking and wakeups. Strict
packages cannot combine these channels with workers, blocking receives,
escaping receiver state, error payload inspection or escaping endpoints.

### Borrowed records

Single-block constructors with a complete, ordered initialization of two
or more fields can use a private stack record. Text inputs and literals
are copied into individually watched owners. Integer and Boolean constants
and distinct empty pointer-vector views are also supported. A read-only
helper can inspect text and scalar fields. Returning a text projection
makes a separate owned copy. An exclusive receiver can append a copied string to a fresh vector
field and inspect the length. Failure before publication drops the
unpublished copy and unwinds the active views through controlled exit.
Cyclic construction sites, user destructors, other field mutation,
aliases of vector fields and escaping records are rejected.

### Packed byte views and direct text errors

Sequential strict programs can construct a fresh byte vector with
`Vec::with_capacity`, append bytes, merge views and return a view from a
helper. A nonpositive reservation is empty. Sizes that cannot fit the
private aligned block and allocation failures trigger controlled exit.
Initialized length counts bytes, capacity counts backing words. A checked
read reports the failing source location and drains the active views.
A fresh, uniquely mutable view can supply a typed byte pointer for the
duration of a native call. Empty views use a private stack slot.

When an indexed string from a managed vector is selected across a forward
branch, the frame can retain a snapshot of its backing. The resulting
borrow has the same restrictions on escaping and loop edges as a slice.

A Unix sequential call can copy a non-null C string result before the next
call. The copy uses the existing lossy UTF-8 conversion. A null return is
unsupported and exits with status 1. A unit result with a directly
constructed text error can transfer its owner through a tail call.
Ignoring the error still releases its backing.

### Synchronous child processes

On Linux x86-64 GNU with `--allow-exec`, the sequential profile accepts
default inherited streams, environment and directory for a direct
`Command::spawn` immediately followed by one `Child::wait`. This also
supports the prelude's `status` and `exec` forwarding paths. Arguments
remain individual strings. The adapter uses glibc posix_spawnp and waitpid.
The sole pid is consumed by reaping, including a retry on EINTR. A signal
maps to 128 plus its number. A failed start skips the wait.

Only the success code and the distinction between success and failure can
be observed. ProcessError payloads, multiple outstanding handles, deferred
reaping, pipes and process configuration are outside this profile. The
compiler checks the registered release body and requires the immediate
wait before accepting a child. No Windows or Darwin process path is enabled.

The parser gate also packages a Linux capture helper using POSIX `sh`.
The shell comes from PATH. The gate checks a missing shell, literal UTF-8
arguments, child exit 7 and scratch cleanup. A checked
`Result<(int, string), string>` can transfer a full-width integer alongside
the existing tagged text result. The callee copies a retained string before
its frame closes. The caller watches that allocation and unpacks the pair
on the success edge only. This requires immediate ordered projection.

### Text and packed vector ownership

The sequential profile can stage owned text on loop edges before replacing
the old values, including swaps. It recognizes the checked success projection
of a text result into an optional string. Invalid UTF-8 takes the absent
branch. Interior NUL is still outside this profile and exits with status 65.
Borrowed string bytes are copied before passing them as a writable vector.
Append through a mutable place publishes the new prefix to its caller.
A separate value copy retains the old prefix even when the append grows
the backing allocation.

On Linux GNU x64, run `python3 scripts/runtime_free_discovery.py BUILD
SPOOL_SOURCE DEPS HOSTED_SPOOL` with the revisions pinned in the script.
The test runs pinned project discovery, manifest reading and child launch
from a nested directory under an outer decoy project. It uses Spool's
existing sh helper and a hosted Spool executable for the child build.
Only the strict launcher is checked for runtime independence.

### Scalar vectors and tagged record returns

The sequential profile reads the compiler's array allocation kind. Scalar
integers and floating-point values occupy words, booleans and bytes use
packed storage, and text views retain their separate ownership rules.
An empty vector passed as a mutable argument still needs an addressable
caller slot. Scalar and packed views use the same Coil append, growth,
snapshot and release operations as the other supported vectors.

A nonescaping record initialized without arguments can contain empty
vectors and one scalar vector built by a checked initializer with a
constant argument. The caller owns the views. The pinned discovery check
extracts the TOML store constructor, slot initializer and insertion method.
A fresh parent can lend its unique child to one direct receiver call.
The compiler checks the field index and layout before permitting a scalar
write or a vector append. The test inserts two rows, reads the integer,
Boolean and float lanes, checks text lengths and injects failures at all
24 allocation sites. This covers the store inside a frame. The complete
decoder still needs structured error propagation and store escape.

Two-word scalar returns preserve both the payload and discriminator.
Both words must be provably numeric on every return using the compiler's
existing ownership analysis. A payload-bearing variant can coexist with
fieldless variants without mapping the discriminator to a Boolean.

A successful fallible record can carry one integer, Boolean or text
field. Only single-use construction without a user destructor is eligible.
The caller receives the scalar bits, an owned text pointer or zero, and
a failure flag through the existing wide result convention. The text lane
holds either the successful field or the error message. A borrowed input
is copied while it is live. A fresh single-use string moves into that lane.
The success projection borrows from a watched slot. Error forwarding moves
the owner only along the exclusive error edge. A checked integer result
can forward a constructed error when the successful integer is discarded.

Nested records containing mutable views still cannot escape. On Linux
x86-64 GNU a sequential SDL string conversion may take a literal null
or a single-use owned address directly from SDL_GetPrefPath or
SDL_GetClipboardText. Its checked nonnull edge calls SDL_free. A
nonallocating guard protects the address if conversion exits early.
A borrow from SDL_GetBasePath cannot enter that ownership path. The
library gate exercises real preference paths, a null result, invalid
UTF-8 and allocation failures. It does not access a system clipboard.

### Checked keys, field updates and transient results

The POSIX string key helper shares the hosted Cranelift byte-hash emitter.
The adapter reads COIL_HASH_SEED once before startup, using OS entropy
when the setting is absent or invalid. Windows strict hashing remains
unsupported. The TOML package retains its own probing, equality and
growth logic. A checked integer store into an exclusive record field
forks a shared backing before modification. A second owner pins
the source during a fork. Indexed text borrows retain the source prefix
and may feed equality or a validated call. They cannot escape in a phi.

A generic unit result can transfer an error with a single message and
constant metadata through immediate propagation. The compiler checks the
callee and the projection, folds proven dictionary guards and verifies
SSA dominance before ordinary ownership and result lowering. Other
effects or escaping boxes remain unsupported. A scalar success field can
be read repeatedly after its discriminant has been checked. A literal
panic reports its source location and drains watched owners through the
existing terminal exit path. This does not implement general unwinding.

On Linux x86-64 GNU, run `python3 scripts/runtime_free_keys.py target/debug
/path/to/deps/stdlib/src` from the repository root with a matching CLI and
hosted archive and the sibling TOML checkout from the Spool gate. This
checks hosted and strict executables, their link maps, full-width words,
table growth, failure cleanup and both generic specialization policies.

### Checking control flow and managed text

Run `python3 -Bu scripts/runtime_free_control.py target/release DEPS` on
x86-64 GNU Linux. Use a matching hosted archive and CLI, with the pinned
Spool standard library at `DEPS/stdlib/src`. The check also packages each
case with an absent archive, audits the strict executable and injects
allocation failures before explicit exit.

Only a proved scalar pair may forward both Option lanes as plain words.
A loop can carry the success word of a structured Result when its incoming
edge is dominated by the checked success path. Failure still transfers the
owned fields. A transparent borrowed error must outlive the forwarding
frame. These rules do not enable arbitrary managed Phi nodes.

Float display currently requires x86-64 GNU Linux with the default C numeric
locale and rounding mode. It searches for a shortest round-tripping decimal
using libc in caller storage. The existing string copy and cleanup routines
own the escaping text. This conservative conversion prioritizes agreement
with hosted output over throughput.

### Parsing a local dependency

On x86-64 GNU Linux, use matching CLI and hosted archive builds, the pinned
stdlib and TOML checkouts under DEPS and the hosted Spool binary identified
in `scripts/runtime_free_spool.py`.

```sh
python3 -Bu scripts/runtime_free_parser.py target/debug DEPS
python3 -Bu scripts/runtime_free_toml.py target/debug DEPS /absolute/path/to/spool
```

The validator reads one file and calls `Toml::decode` from the dependency.
It inspects the table returned on the success arm. It exits with 0 for a valid document, 2 for a
parse error, 3 for a read error or 64 for incorrect usage. The test uses
a disposable project, replays the native build arguments as arrays, checks
the strict link map and injects allocation failures. The caller reserves slots for an
immutable indexed record and retains each initialized column of its
nested store before the parser releases its own views. The lowering
checks each field against the factory MIR. It rejects custom destructors,
repeated execution of the same publication site and unverified escapes.
A checked wrapper can pass the caller's destination through to a decoder
when the success arm returns that same immutable record. The error arm
may convert a scalar tagged error to watched text. Propagation with
`?` moves the error into its destination and clears the source watch.
An indexed record can also pass through a helper that returns either a
projection or no value. The caller reserves a destination for a single
publication. A present value retains the store columns before the source
frame releases them. Absence uses the null niche. The caller must match
the option immediately. A non-optional projection can reuse its destination
inside a loop when its only use is the next synchronous call. The call
must return a scalar or independent owned text and cannot receive writable
arguments. Unproved aliases and other repeated publications remain unsupported.

The same parser gate checks empty aggregate returns and errors containing
an integer and owned text. An empty vector field without a proved element
layout supports length inspection only. Returning a shared record this way
does not authorize concurrent mutation or identity operations. The scratch
path checks on GNU Linux x64 use the native wall clock and verify success,
reuse and failure under a temporary home directory.

The NUL-free text subset supports unsigned byte ordering with prefix and
equality checks. A sorted insertion can copy a watched row before replacing
its slot. Immediate `read_text(path).ok()` uses the existing file reader
and discards the error only at the explicit projection.

On GNU Linux x64 an exclusive local owner of native blocks requires a
verified empty constructor, matching libc calloc and free, a checked
append and a registered destructor calling the same forward release loop
as reset. A pending allocation stays guarded until the append commits.
Passing the owner through arbitrary loop merges remains unsupported.
Run the Linux SDK gate from the repository root with

```
python3 -Bu scripts/runtime_free_arena.py target/debug MAINSPRING VULKAN_LIB_DIR
```

MAINSPRING must have resolved stdlib and vulkan packages in `.spool/deps`.
The gate exercises reset, growth, final drop and allocation failures
before exit. It does not create a graphics device.

A constant record factory may return a fully initialized scalar record
for a read-only local loan. All-zero scalar array literals in that record
use independent word views. The compiler checks the packed field kinds
and every element. Repeated zero-argument constructors with scalar and
zero-array fields can populate a homogeneous, initially empty local
vector. Its elements are pointers to independent frame-owned records.
The compiler checks all aliases before lowering. Returning the record vector,
passing its internal pointers directly to C and receiving foreign
structs by value remain unsupported.

An indexed child read multiple times in a loop gets its own record and
retained store columns. An immediate single read can still borrow the
reusable destination. Only read-only projections and synchronous consumers
with independent results may use these children. Optional repeated
children and writable aliases remain unsupported. Coil registers each
node before field initialization and drains the chain on return or fatal
allocation failure. Storage grows with the number of constructions until
the enclosing call finishes, even for children last used inside the loop.

Single-threaded GNU Linux x64 programs may project `list_dir(path).ok()`
or match the result directly. The adapter closes its cursor before
return or fatal allocation exit. Coil owns the sorted vector and its
UTF-8 names. A direct error projection can pass the fieldless IoError
tag to a helper that only matches its variants. The compiler derives
discriminants from the built-in enum. No boxed error pointer escapes.

A helper returning an indexed text field can copy the element before
releasing the pinned source column if another return arm proves the
result is text with a string literal.

MIR destination propagation removes trivial receiver merges before checking
exclusive use. Recursive calls require the same checked signature on the
backedge and a verified result on completion. Indexed text replacement
builds a detached copy before publishing it, so failed construction can
drain the initialized prefix. This costs a copy of the entire row vector
on each replacement. POSIX rename and file removal currently accept
only ignored results and immediate success tests. Removal uses unlink so
empty directories survive. Discarding both verified writer status lanes
still performs the write. Inspecting an error requires its full payload.

When a function returns a loop-carried text value, each borrowed text
merge in that loop profile stages a fresh copy before releasing the
previous iteration. This also covers a result that passes through another
loop. The returned copy remains valid after the frame closes. It can be
expensive for long accumulators.

A synchronous native string parameter may borrow a NUL-terminated
temporary. The caller drops a unique argument after the call. Repeated
reads use the existing watched slot and its enclosing cleanup. Neither
case permits returning an alias through a native string result. Native
functions must honor the call-scoped borrow.

### Typed enum calls and contiguous native output

The opt-in scalar call path carries an enum discriminant and two or
three integer payloads in checked MIR lanes. Cranelift assigns arguments
and results. Optional scalar pairs can be forwarded through a helper
with a single returning tail call. The compiler verifies recursive edges
against the completed signature.

An exclusive local vector of factory records may cross a synchronous
mutable C struct-array boundary. Coil allocates a separate aligned image,
copies in the caller's fields and writes changes back before releasing the
temporary on frame cleanup. The compiler checks the archived C offsets
and flattened native signature. The supported fields are unsigned integer
scalars and fixed unsigned integer arrays. The pointer is borrowed only
for the call. A count query can pass a proven literal null before a typed
fill call. Other conflicting signatures are rejected. A read-only Coil
helper may inspect the records and return independently owned names.
Borrowed row pointers cannot escape. Successful text vectors and structured
errors use the existing wide result convention and caller-owned views.

A fallible scalar enum can return its tag and integer fields alongside
a status and an independently owned text error. A checked success edge
can unpack the enum or project a Boolean from a scalar result. Failure
propagation moves the watched error once. Synchronous helpers may inspect
inline record fields when their return cannot borrow those fields.

An immediate return of a fallible string vector can pass the original
caller output slot through to its producer. A tagged error passes through
unchanged. For temporary text inputs, the verifier requires a producer
whose rows own their contents. An input vector, a borrowed append or an
unverified pass-through prevents that proof.

### Fallible text and discarded successes

A checked record result can move its one owned text error into a
scalar result on the proven failure edge. For a vector result with a
discarded success, the caller keeps the output slot in its cleanup
frame. The verifier distinguishes this case from a discarded error by
checking the actual projections on both edges.

A fallible pair ending in text uses the existing tagged text lane and
one additional word. That word is either an integer or a second owned
string on success and zero on failure. All successful returns must agree
on its type. The caller watches both strings before reading the fields.
The supported text pair requires a borrowed first element, a checked
second keep, and immediate destructuring on the success path. A single
unconditional forwarding jump is allowed when its target has no other
predecessor. Other product layouts and general recursive enums still
require separate ownership proofs.

### Linux checkout and constraint scanning

On x86-64 GNU Linux the opt-in path can inspect a populated Git checkout
and remove a mismatched tree. The adapter walks descendants with directory
descriptors and no-follow opens. It checks the directory identity again
before removing a name. Parent components of the original path follow
normal kernel resolution. This is not a sandbox. A final symlink is
unlinked as a leaf. A trailing slash on a symlink reports failure without
emptying its target, even on hosts where the hosted implementation can
empty that target before failing. Root, final dot and final dot-dot
removals are refused. Only status checks and discarded filesystem errors
are supported here. Inspecting an unsupported error payload fails packaging.

For a fallible vector of strings the caller may provide a fresh place or
transfer a last-use view to a helper that appends owned rows. The verifier
traces the written view back to one argument, including through loop merges.
An indexed text loan must stay live until the helper copies it. An independent
text result can escape the call when the helper cannot store the loan.
Canonical paths are decoded through the same lossy UTF-8 conversion as
other native text inputs.

Run the disposable Linux checkout tests from the repository root with
matching CLI and hosted archive in BUILD. DEPS contains the checkouts
pinned in scripts/runtime_free_discovery.py.

```sh
python3 scripts/runtime_free_checkout.py BUILD SPOOL_SOURCE DEPS LIBTLS
```

This exercises Spool modules with offline Git, a populated lock, a root
manifest and a path dependency. Full Spool additionally reaches scoped
parallel downloads, socket readiness and other services. The synchronous
spinner uses the existing POSIX shell. It cannot supply task scope or
scheduler semantics. Unsupported calls reject the package before linking.

### Row ownership and offline resolution

The checkout gate also builds the pinned resolver, tag parser, version
selector, Git checkout helper and lock serializers as ordinary programs.
It tests fresh and cached file-only Git checkouts in disposable directories.
It never enables a network transport. Each strict build supplies an absent
runtime archive and checks the resulting imports and link map.

A returned vector prefix can depend on another vector even when each
new element is owned. The compiler traces each returned field through
checked writes, helper calls and loop merges. A product requiring detached
fields rejects input-dependent prefixes and unknown producers. An empty
default can take a known read-only vector layout only at a single-use
call, including through wrappers that add other empty defaults. The
ordinary scalar enum layout supplies the tag and payload lanes for loop
merges. Every incoming edge must agree on the layout.

A vector selected at a branch or loop join may acquire a managed backing
on a later iteration. Before taking a longer-lived element projection,
pin the current backing through a private view. A retained append copies
the string before it can replace that backing. In a multi-input builder
only one prefix may be writable. Every return must trace back to that
prefix and all other inputs must remain read-only through alias analysis.
The compiler also accepts a scalarized text array with a single adjacent
checked index. Only the selected text is copied into a cleanup watch.

The checkout gate compares these cases against hosted execution using
Spool's pin and trust flags and its native library search. It also checks
that partial construction and failed writes leave no live allocations.
These module checks do not establish full executable or download support.

### Scheduler integration boundary

Test the separate scheduler changes in a disposable checkout. Apply its
typed entry and root exchange together, then its readiness patch. The
entry must be included in capability analysis and lowered with the same
checked native signature machinery as the main entry. Save and restore
the view and text-watch chains as a pair at each stack switch. Merely
linking a no-argument entry does not supply scoped captures, joins or
readiness. The normal strict package rejects unavailable services.
