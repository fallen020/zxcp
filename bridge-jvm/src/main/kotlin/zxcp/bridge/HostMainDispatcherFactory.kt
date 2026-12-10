// SPDX-License-Identifier: GPL-3.0-or-later

package zxcp.bridge

import kotlinx.coroutines.InternalCoroutinesApi
import kotlinx.coroutines.MainCoroutineDispatcher
import kotlinx.coroutines.internal.MainDispatcherFactory
import java.util.concurrent.Executors
import kotlin.coroutines.CoroutineContext

/** Factory list type named by the dispatcher factory contract. */
@OptIn(InternalCoroutinesApi::class)
private typealias DispatcherFactories = List<MainDispatcherFactory>

/** Provides the main dispatcher extensions expect from the host application. */
@OptIn(InternalCoroutinesApi::class)
class HostMainDispatcherFactory : MainDispatcherFactory {
    override val loadPriority: Int = Int.MAX_VALUE

    override fun createDispatcher(allFactories: DispatcherFactories): MainCoroutineDispatcher = HostMainDispatcher
}

/** Single-threaded main dispatcher backed by a daemon worker thread. */
object HostMainDispatcher : MainCoroutineDispatcher() {
    private val executor =
        Executors.newSingleThreadExecutor { runnable ->
            Thread(runnable, "host-main").apply { isDaemon = true }
        }

    override val immediate: MainCoroutineDispatcher
        get() = this

    override fun dispatch(
        context: CoroutineContext,
        block: Runnable,
    ) {
        executor.execute(block)
    }

    override fun isDispatchNeeded(context: CoroutineContext): Boolean = true

    override fun toString(): String = "HostMainDispatcher"
}
