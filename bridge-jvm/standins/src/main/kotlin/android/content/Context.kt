// SPDX-License-Identifier: GPL-3.0-or-later

package android.content

import android.preference.PreferenceManager
import java.io.File

/** Minimal stand-in for the Android context type referenced by extensions. */
open class Context {
    /** Returns a fixed stand-in package name. */
    open fun getPackageName(): String = PACKAGE_NAME

    /** Returns this context, which is also the application context. */
    open fun getApplicationContext(): Context = this

    /** Returns a writable cache directory under the runtime temp directory. */
    open fun getCacheDir(): File = runtimeDir("zxcp-cache")

    /** Returns a writable files directory under the runtime temp directory. */
    open fun getFilesDir(): File = runtimeDir("zxcp-files")

    private fun runtimeDir(name: String): File {
        val user =
            (System.getProperty("user.name") ?: "user")
                .replace('/', '_')
                .replace('\\', '_')
        val dir = File(File(System.getProperty("java.io.tmpdir"), user), name)
        dir.mkdirs()
        return dir
    }

    /** Returns the named in-memory preferences store for this stand-in. */
    open fun getSharedPreferences(
        name: String,
        mode: Int,
    ): SharedPreferences = PreferenceManager.getSharedPreferences(this, name)

    companion object {
        const val MODE_PRIVATE = 0

        const val PACKAGE_NAME = "zxcp"
    }
}
