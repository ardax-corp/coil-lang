# Linux Vulkan dispatch checks

These optional inputs use the native dependencies from Mainspring
`274ce8ddcc78c47f13abec2ca3ee3e65a67ef69f` with its resolved SDKs,
libmainspring archive and SDL3 library. Use Linux x86-64 GNU with an ICD
supporting VK_EXT_debug_utils (software rendering is sufficient).

Copy each input to a temporary .coil entry. From the engine checkout use
the same roots, grants and native link inputs as a Wire desktop build.
Supply --allow-exit and --no-build-cache. Package the two positive inputs
both normally and with --runtime-free and COIL_RT_LIB=/absent.a. Require
status zero and no output. Check the strict linker map for libmainspring.a,
the loader and the absence of libcoil.a.

- loader compares an indirect global version query with the direct result.
  It also checks that an instance command cannot be resolved globally.
- debug creates an instance, registers a native debug messenger, then
  destroys the messenger and instance through the SDK. The callback stays
  native. This check does not generate validation messages.
- wrong declares an incompatible output width.
- mismatch changes the instance between lookup and invocation.

The two negative inputs must be rejected by strict packaging before link.
Do not execute them.

## Linux delivery and cleanup controls

The cleanup input calls the real engine instance constructor, releases the
instance and forwards a deliberate error through its error-only helper. It
exits successfully only for the expected message. With an absent ICD the
driver error instead reaches the caller and yields status 1.

To distinguish registration from delivery, compile submit.c with the Vulkan
SDK headers and run the debug binaries again. This process-local probe is
only for this single-threaded control. It forwards creation to the real
loader and sends a warning via vkSubmitDebugUtilsMessageEXT after successful
registration. It leaves the registered callback unchanged.

```sh
cc -Wall -Werror -fPIC -shared submit.c -ldl -o submit.so
for exe in ./debug-host ./debug-free; do
    LD_PRELOAD="$PWD/submit.so" "$exe" >stdout.log 2>stderr.log || exit 1
    test ! -s stdout.log || exit 1
    echo 'mainspring: vulkan warning: Coil debug delivery check' | cmp - stderr.log || exit 1
done
```
