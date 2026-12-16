// SPDX-License-Identifier: GPL-3.0-or-later

package zxcp.bridge

import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonArray
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.buildJsonObject
import java.io.ByteArrayOutputStream
import java.nio.file.Files
import java.nio.file.Path
import java.util.zip.ZipEntry
import java.util.zip.ZipOutputStream
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFailsWith
import kotlin.test.assertNotEquals
import kotlin.test.assertTrue

class JarVerifierTest {
    @Test
    fun `signed fixture has one expected signer digest`() {
        assertEquals(listOf(FIXTURE_DIGEST), JarVerifier.signerDigests(fixture().toString()))
    }

    @Test
    fun `unsigned jar has no signer digest`() {
        val directory = tempDir("unsigned")
        try {
            val path = createJar(directory.resolve("unsigned.jar"), "content.txt")
            assertTrue(JarVerifier.signerDigests(path.toString()).isEmpty())
        } finally {
            directory.toFile().deleteRecursively()
        }
    }

    @Test
    fun `jars signed by different keys have different digests`() {
        val directory = tempDir("signed")
        try {
            val first = signedJar(directory.resolve("first"), "first-key")
            val second = signedJar(directory.resolve("second"), "second-key")
            assertNotEquals(
                JarVerifier.signerDigests(first.toString()),
                JarVerifier.signerDigests(second.toString()),
            )
        } finally {
            directory.toFile().deleteRecursively()
        }
    }

    @Test
    fun `verify jar rpc returns the signed fixture digest`() {
        assertEquals(listOf(FIXTURE_DIGEST), rpcDigests(fixture().toString()))
    }

    @Test
    fun `verify jar rpc reports unsigned jars and changed signers`() {
        val directory = tempDir("rpc")
        try {
            val unsigned = createJar(directory.resolve("rpc-unsigned.jar"), "content.txt")
            val changed = signedJar(directory.resolve("rpc-changed"), "changed-key")
            assertTrue(rpcDigests(unsigned.toString()).isEmpty())
            assertNotEquals(listOf(FIXTURE_DIGEST), rpcDigests(changed.toString()))
        } finally {
            directory.toFile().deleteRecursively()
        }
    }

    @Test
    fun `a tampered entry is rejected`() {
        val directory = tempDir("tampered")
        try {
            val store = generateKey(directory, "signer")
            val jar = createJar(directory.resolve("extension.jar"), "content.txt")
            sign(jar, store, "signer")
            tamper(jar)

            assertFailsWith<VerificationException> { JarVerifier.signerDigests(jar.toString()) }
        } finally {
            directory.toFile().deleteRecursively()
        }
    }

    @Test
    fun `jar with two signers is rejected`() {
        val directory = tempDir("two-signers")
        try {
            val store = generateKey(directory, "one")
            generateKey(directory, "two", reuse = store)
            val jar = createJar(directory.resolve("extension.jar"), "content.txt")
            sign(jar, store, "one")
            sign(jar, store, "two")
            assertFailsWith<VerificationException> { JarVerifier.signerDigests(jar.toString()) }
        } finally {
            directory.toFile().deleteRecursively()
        }
    }

    @Test
    fun `jar signed with a certificate chain uses the leaf digest`() {
        val directory = tempDir("chain")
        try {
            val (jar, leafCertificate) = chainSignedJar(directory)
            val expected =
                java.security.MessageDigest
                    .getInstance("SHA-256")
                    .digest(Files.readAllBytes(leafCertificate))
                    .joinToString("") { "%02x".format(it) }

            assertEquals(listOf(expected), JarVerifier.signerDigests(jar.toString()))
        } finally {
            directory.toFile().deleteRecursively()
        }
    }

    @Test
    fun `jar with a large entry verifies and tampering is rejected`() {
        val directory = tempDir("large")
        try {
            val store = generateKey(directory, "signer")
            val jar = directory.resolve("extension.jar")
            ZipOutputStream(Files.newOutputStream(jar)).use { archive ->
                archive.putNextEntry(ZipEntry("content.bin"))
                archive.write(ByteArray(2 * 1024 * 1024) { index -> (index % 251).toByte() })
                archive.closeEntry()
            }
            sign(jar, store, "signer")

            assertEquals(1, JarVerifier.signerDigests(jar.toString()).size)

            val tamperedJar = directory.resolve("tampered.jar")
            java.util.zip
                .ZipFile(jar.toFile())
                .use { source -> copyEntries(source, tamperedJar, "content.bin") }
            Files.move(tamperedJar, jar, java.nio.file.StandardCopyOption.REPLACE_EXISTING)
            assertFailsWith<VerificationException> { JarVerifier.signerDigests(jar.toString()) }
        } finally {
            directory.toFile().deleteRecursively()
        }
    }

    @Test
    fun `verify jar frame serialises a backslash path as a json string`() {
        val path = """C:\Users\me\extensions\fixture.jar"""
        val frame =
            Json.parseToJsonElement(verifyJarFrame(path)) as? JsonObject
                ?: error("frame is not an object")
        val params = frame["params"] as? JsonObject ?: error("frame has no params")
        assertEquals(path, (params["jarPath"] as? JsonPrimitive)?.content)
    }

    private fun verifyJarFrame(path: String): String =
        buildJsonObject {
            put("jsonrpc", JsonPrimitive("2.0"))
            put("id", JsonPrimitive(1))
            put("method", JsonPrimitive("verifyJar"))
            put(
                "params",
                buildJsonObject { put("jarPath", JsonPrimitive(path)) },
            )
        }.toString()

    private fun rpcDigests(path: String): List<String> {
        val frame = verifyJarFrame(path)
        val output = ByteArrayOutputStream()
        BridgeServer().serve(frame.byteInputStream(), output)
        val response =
            Json.parseToJsonElement(output.toString(Charsets.UTF_8)) as? JsonObject
                ?: error("response is not an object")
        val result = response["result"] as? JsonObject ?: error("response has no result")
        val digests = result["signerDigests"] as? JsonArray ?: error("result has no digests")
        return digests.map { (it as? JsonPrimitive)?.content ?: error("digest is not a string") }
    }

    private fun tempDir(prefix: String): Path {
        val root = Path.of(System.getProperty("java.io.tmpdir"), "zxcp")
        Files.createDirectories(root)
        return Files.createTempDirectory(root, "$prefix-")
    }

    private fun fixture(): Path = Path.of(System.getProperty("zxcp.fixture.dir"), "fixture.jar")

    private fun tamper(jar: Path) {
        val copy = jar.resolveSibling("tampered.jar")
        java.util.zip
            .ZipFile(jar.toFile())
            .use { source -> copyEntries(source, copy) }
        Files.move(copy, jar, java.nio.file.StandardCopyOption.REPLACE_EXISTING)
    }

    private fun copyEntries(
        source: java.util.zip.ZipFile,
        copy: Path,
        tamperedEntry: String = "content.txt",
    ) {
        ZipOutputStream(Files.newOutputStream(copy)).use { target ->
            source.stream().forEach { entry -> copyEntry(source, target, entry, tamperedEntry) }
        }
    }

    private fun copyEntry(
        source: java.util.zip.ZipFile,
        target: ZipOutputStream,
        entry: ZipEntry,
        tamperedEntry: String,
    ) {
        val bytes =
            if (entry.name == tamperedEntry) {
                "tampered content".toByteArray()
            } else {
                source.getInputStream(entry).readBytes()
            }
        target.putNextEntry(ZipEntry(entry.name))
        target.write(bytes)
        target.closeEntry()
    }

    private fun keytool(vararg arguments: String) {
        run(listOf("keytool") + arguments.toList())
    }

    private data class ChainPaths(
        val caStore: Path,
        val leafStore: Path,
        val request: Path,
        val leafCertificate: Path,
        val caCertificate: Path,
    )

    private fun genKeyPair(
        store: Path,
        alias: String,
        extension: String? = null,
    ) {
        val arguments =
            mutableListOf(
                "-genkeypair",
                "-alias",
                alias,
                "-keyalg",
                "RSA",
                "-keysize",
                "2048",
                "-validity",
                "365",
                "-dname",
                "CN=$alias",
                "-keystore",
                store.toString(),
                "-storetype",
                "PKCS12",
                "-storepass",
                STORE_PASSWORD,
                "-noprompt",
            )
        if (extension != null) {
            arguments += listOf("-ext", extension)
        }
        keytool(*arguments.toTypedArray())
    }

    private fun createChain(directory: Path): ChainPaths {
        Files.createDirectories(directory)
        val paths =
            ChainPaths(
                caStore = directory.resolve("ca.p12"),
                leafStore = directory.resolve("leaf.p12"),
                request = directory.resolve("leaf.csr"),
                leafCertificate = directory.resolve("leaf.crt"),
                caCertificate = directory.resolve("ca.crt"),
            )
        genKeyPair(paths.caStore, "ca", "BasicConstraints:critical=ca:true")
        genKeyPair(paths.leafStore, "leaf")
        keytool(
            "-certreq",
            "-alias",
            "leaf",
            "-keystore",
            paths.leafStore.toString(),
            "-storepass",
            STORE_PASSWORD,
            "-file",
            paths.request.toString(),
        )
        return paths
    }

    private fun chainSignedJar(directory: Path): Pair<Path, Path> {
        val paths = createChain(directory)
        keytool(
            "-gencert",
            "-alias",
            "ca",
            "-keystore",
            paths.caStore.toString(),
            "-storepass",
            STORE_PASSWORD,
            "-infile",
            paths.request.toString(),
            "-outfile",
            paths.leafCertificate.toString(),
            "-validity",
            "365",
            "-ext",
            "BasicConstraints:critical=ca:false",
        )
        keytool(
            "-exportcert",
            "-alias",
            "ca",
            "-keystore",
            paths.caStore.toString(),
            "-storepass",
            STORE_PASSWORD,
            "-file",
            paths.caCertificate.toString(),
        )
        keytool(
            "-importcert",
            "-alias",
            "ca",
            "-keystore",
            paths.leafStore.toString(),
            "-storepass",
            STORE_PASSWORD,
            "-file",
            paths.caCertificate.toString(),
            "-noprompt",
        )
        keytool(
            "-importcert",
            "-alias",
            "leaf",
            "-keystore",
            paths.leafStore.toString(),
            "-storepass",
            STORE_PASSWORD,
            "-file",
            paths.leafCertificate.toString(),
        )
        val jar = createJar(directory.resolve("extension.jar"), "content.txt")
        sign(jar, paths.leafStore, "leaf")
        return jar to paths.leafCertificate
    }

    private fun signedJar(
        directory: Path,
        alias: String,
    ): Path {
        Files.createDirectories(directory)
        val store = generateKey(directory, alias)
        val jar = createJar(directory.resolve("extension.jar"), "content.txt")
        sign(jar, store, alias)
        return jar
    }

    private fun createJar(
        path: Path,
        entry: String,
    ): Path {
        ZipOutputStream(Files.newOutputStream(path)).use { archive ->
            archive.putNextEntry(ZipEntry(entry))
            archive.write("fixture content".toByteArray())
            archive.closeEntry()
        }
        return path
    }

    private fun generateKey(
        directory: Path,
        alias: String,
        reuse: Path? = null,
    ): Path {
        val store = reuse ?: directory.resolve("$alias.p12")
        val command =
            mutableListOf(
                "keytool",
                "-genkeypair",
                "-alias",
                alias,
                "-keyalg",
                "RSA",
                "-keysize",
                "2048",
                "-validity",
                "1",
                "-dname",
                "CN=$alias",
                "-keystore",
                store.toString(),
                "-storetype",
                "PKCS12",
                "-storepass",
                STORE_PASSWORD,
                "-keypass",
                STORE_PASSWORD,
                "-noprompt",
            )
        run(command)
        return store
    }

    private fun sign(
        jar: Path,
        store: Path,
        alias: String,
    ) {
        run(
            listOf(
                "jarsigner",
                "-keystore",
                store.toString(),
                "-storepass",
                STORE_PASSWORD,
                jar.toString(),
                alias,
            ),
        )
    }

    private fun run(command: List<String>) {
        val process = ProcessBuilder(command).redirectErrorStream(true).start()
        val output = ByteArrayOutputStream()
        process.inputStream.use { it.copyTo(output) }
        val status = process.waitFor()
        assertEquals(0, status, "${command.first()} failed: $output")
    }

    private companion object {
        const val STORE_PASSWORD = "changeit"
        const val FIXTURE_DIGEST =
            "23c969f8fc31a916eac124489b404f936" + "501372e1bafa1ee6536cdc06fa4e7a8"
    }
}
