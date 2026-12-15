// SPDX-License-Identifier: GPL-3.0-or-later

package zxcp.bridge

import android.app.Application
import android.preference.PreferenceManager
import eu.kanade.tachiyomi.network.NetworkHelper
import eu.kanade.tachiyomi.source.Source
import eu.kanade.tachiyomi.source.SourceFactory
import kotlinx.serialization.json.Json
import uy.kohesive.injekt.Injekt
import uy.kohesive.injekt.api.FullTypeReference
import java.io.File
import java.io.IOException
import java.net.URLClassLoader
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicBoolean
import java.util.jar.JarFile

/** A failure to load or classify an extension. */
class ExtensionException(
    message: String,
) : Exception(message)

/** The sources published by one loaded extension. */
class LoadedExtension(
    val sources: List<Source>,
    val packageName: String = "",
) {
    /** Finds a source by its id or, ignoring case, by its name. */
    fun find(id: String): Source? {
        val match = sources.find { it.id.toString() == id || it.name.equals(id, ignoreCase = true) }
        return match
    }
}

/** Reads the manifest of a JAR and instantiates the classes it names. */
object ExtensionLoader {
    private val loaded = ConcurrentHashMap<String, LoadedExtension>()

    private val metaDataTag = Regex("""<meta-data\b[^>]*/?>""")
    private val nameAttribute = Regex("""android:name\s*=\s*"([^"]*)"""")
    private val valueAttribute = Regex("""android:value\s*=\s*"([^"]*)"""")
    private val packageAttribute = Regex("""<manifest\b[^>]*package\s*=\s*"([^"]*)"""")

    /** Checks a manifest declaration such as `1.6` against the supported set. */
    fun validateVersion(declared: String) {
        val parts = declared.split('.')
        val major = parts.getOrNull(0)?.toIntOrNull()
        val minor = parts.getOrNull(1)?.toIntOrNull()
        if (major != 1 || minor == null || minor !in SUPPORTED_LIBRARY_VERSIONS) {
            fail("unsupported extension library version: $declared")
        }
    }

    /** Checks the declared library version in a JAR before any class is loaded. */
    fun validateLibraryVersion(jarPath: String) {
        val declared =
            manifestAttributes(jarPath)["tachiyomix.extensionLib"]
                ?: fail("extension manifest has no library version")
        validateVersion(declared)
    }

    /**
     * Loads and caches the sources of the extension at `jarPath` for this JVM instance.
     * Snapshot: sources loaded on first use stay for this bridge process; installing an
     * update does not refresh a running bridge, and publication only acknowledges the file.
     */
    fun load(jarPath: String): LoadedExtension {
        val cached = loaded.computeIfAbsent(jarPath) { path -> loadOnce(path) }
        return cached
    }

    private val hostServicesRegistered = AtomicBoolean(false)

    private fun loadOnce(jarPath: String): LoadedExtension {
        registerHostServices()
        val manifest = readManifest(File(jarPath))
        val attributes = parseAttributes(manifest)
        val declared =
            attributes["tachiyomix.extensionLib"]
                ?: fail("extension manifest has no library version")
        validateVersion(declared)
        val className =
            attributes["tachiyomi.extension.class"]
                ?: attributes["tachiyomi.extension.factory"]
                ?: fail("extension manifest declares no source or factory class")
        val packageName =
            packageAttribute
                .find(manifest)
                ?.groupValues
                ?.get(1)
                .orEmpty()
        val loader = URLClassLoader(arrayOf(File(jarPath).toURI().toURL()), javaClass.classLoader)
        val namespace = packageName.ifBlank { File(jarPath).nameWithoutExtension }
        val sources =
            PreferenceManager.withNamespace(namespace) {
                instantiate(className, packageName, loader)
            }
        if (sources.isEmpty()) {
            fail("extension declared no sources")
        }
        return LoadedExtension(sources, packageName)
    }

    private fun instantiate(
        className: String,
        packageName: String,
        loader: URLClassLoader,
    ): List<Source> {
        val sources = mutableListOf<Source>()
        className.split(';').map(String::trim).filter(String::isNotEmpty).forEach { declared ->
            val name = if (declared.startsWith(".")) "$packageName$declared" else declared
            val instance = Class.forName(name, true, loader).getDeclaredConstructor().newInstance()
            when (instance) {
                is SourceFactory -> sources.addAll(instance.createSources())
                is Source -> sources.add(instance)
                else -> fail("$name is not a source or a factory")
            }
        }
        return sources
    }

    private fun manifestAttributes(jarPath: String): Map<String, String> {
        val file = File(jarPath)
        if (!file.isFile) {
            fail("extension JAR not found: $jarPath")
        }
        return parseAttributes(readManifest(file))
    }

    private fun readManifest(file: File): String {
        val archive =
            try {
                JarFile(file)
            } catch (error: IOException) {
                val detail = error.message?.takeIf(String::isNotBlank) ?: "the file could not be read"
                fail("cannot read extension JAR ${file.path}: $detail")
            }
        return archive.use { jar ->
            val entry =
                jar.getJarEntry("AndroidManifest.xml")
                    ?: fail("extension has no AndroidManifest.xml")
            jar.getInputStream(entry).bufferedReader().useLines { lines ->
                lines.joinToString("\n")
            }
        }
    }

    private fun parseAttributes(manifest: String): Map<String, String> {
        val result = mutableMapOf<String, String>()
        metaDataTag.findAll(manifest).forEach { tag ->
            val name = nameAttribute.find(tag.value)?.groupValues?.get(1)
            val value = valueAttribute.find(tag.value)?.groupValues?.get(1)
            if (name != null && value != null) {
                result[name] = value
            }
        }
        return result
    }

    private fun registerHostServices() {
        if (!hostServicesRegistered.compareAndSet(false, true)) {
            return
        }
        val application = Application()
        Injekt.addSingleton(object : FullTypeReference<Application>() {}, application)
        Injekt.addSingleton(object : FullTypeReference<NetworkHelper>() {}, NetworkHelper(application))
        Injekt.addSingleton(object : FullTypeReference<Json>() {}, Json { ignoreUnknownKeys = true })
    }

    private fun fail(message: String): Nothing = throw ExtensionException(message)
}
