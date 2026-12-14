<!-- SPDX-License-Identifier: GPL-3.0-or-later -->

# Probe fixtures

The probe extension JARs are built by Gradle from `src/probe/` against this
project's own `:api` stand-ins. They are not checked in.

- Build inputs: the `:api` and `:standins` projects plus the pinned Maven
  Central dependencies declared in the build files. No third-party
  extension artifact is fetched or extracted at build or test time.
- Offline builds: the gate itself does not pass `--offline`. After one full
  dependency resolve (the Gradle wrapper distribution, plugins, and Maven
  Central artifacts), the tasks also run with `--offline` from the cache.
- Shapes: `probe.HookSource` is a single-source `HttpSource` implementing
  base URL, name and language, request and parse hooks, a filter list, and
  a configurable preference screen, so its data entry points are exercised
  only through the hooks. `probefactory.FactoryProbe` is a `SourceFactory`
  publishing two hook sources. `probeparsed.ParsedFactory` publishes a
  selector-based parsed source and a source overriding the suspend image
  URL entry point directly.
- Descriptor coverage: `src/integrationTest/resources/published-descriptors.txt`
  lists measured signature names from the published 1.6 API surface
  (class, method, and parameter types only, no code). The conformance test
  asserts every entry exists on the stand-in classes.

## Signed fixture provenance

`fixture.jar` in this directory is a frozen, checked-in signed binary: its
signer digest is pinned in `JarVerifierTest`, so the file must not be
regenerated silently. The sources under `src/fixture/` and the `fixtureJar`
Gradle task produce only the unsigned precursor (`fixture-unsigned.jar`) for
manual re-signing; no signing key is stored in this repository. To refresh
the fixture, build the unsigned precursor, sign it by hand with the holder's
key, replace `fixture.jar`, and update the pinned digest in
`JarVerifierTest` in the same change.
