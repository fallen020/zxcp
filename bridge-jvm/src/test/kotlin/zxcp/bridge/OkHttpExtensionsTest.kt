// SPDX-License-Identifier: GPL-3.0-or-later

package zxcp.bridge

import eu.kanade.tachiyomi.network.asObservable
import eu.kanade.tachiyomi.network.await
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.async
import kotlinx.coroutines.runBlocking
import okhttp3.Call
import okhttp3.Callback
import okhttp3.EventListener
import okhttp3.MediaType
import okhttp3.MediaType.Companion.toMediaType
import okhttp3.Protocol
import okhttp3.Request
import okhttp3.Response
import okhttp3.ResponseBody
import okhttp3.ResponseBody.Companion.toResponseBody
import okio.Buffer
import okio.BufferedSource
import okio.Timeout
import rx.schedulers.Schedulers
import java.io.IOException
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import kotlin.coroutines.CoroutineContext
import kotlin.reflect.KClass
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNull
import kotlin.test.assertTrue

class OkHttpExtensionsTest {
    @Test
    fun `cancellation after delivery does not cancel the call and body stays readable`() {
        val fakeCall = FakeCall(blocking = false)
        val delivered = mutableListOf<Response>()
        var completed = false
        var failure: Throwable? = null

        val subscription =
            fakeCall.asObservable().subscribe(
                { delivered += it },
                { failure = it },
                { completed = true },
            )
        subscription.unsubscribe()

        assertTrue(completed, "the response was not completed")
        assertNull(failure)
        assertFalse(fakeCall.isCanceled(), "the call was cancelled after delivery")
        assertEquals(1, delivered.size)
        assertEquals("hello", delivered[0].body.string())
    }

    @Test
    fun `cancellation before delivery still cancels the call`() {
        val fakeCall = FakeCall(blocking = true)
        val delivered = mutableListOf<Response>()
        var failure: Throwable? = null

        val subscription =
            fakeCall
                .asObservable()
                .subscribeOn(Schedulers.newThread())
                .subscribe(
                    { delivered += it },
                    { failure = it },
                    {},
                )

        assertTrue(fakeCall.started.await(5, TimeUnit.SECONDS), "the call did not start")
        subscription.unsubscribe()
        assertTrue(fakeCall.finished.await(5, TimeUnit.SECONDS), "the call did not finish")

        assertTrue(fakeCall.isCanceled(), "the in-flight call was not cancelled")
        assertTrue(delivered.isEmpty(), "a response was delivered after cancellation")
        assertNull(failure)
    }

    @Test
    fun `cancellation during synchronous downstream parse still cancels the call`() {
        val fakeCall = FakeCall(blocking = false)
        val parseEntered = CountDownLatch(1)
        val parseRelease = CountDownLatch(1)
        val parseFinished = CountDownLatch(1)

        val subscription =
            fakeCall
                .asObservable()
                .map { response ->
                    parseEntered.countDown()
                    try {
                        parseRelease.await(5, TimeUnit.SECONDS)
                        response.body.string()
                    } finally {
                        parseFinished.countDown()
                    }
                }.subscribeOn(Schedulers.newThread())
                .subscribe({}, {}, {})

        assertTrue(parseEntered.await(5, TimeUnit.SECONDS), "parsing did not start")
        subscription.unsubscribe()
        parseRelease.countDown()
        assertTrue(parseFinished.await(5, TimeUnit.SECONDS), "parsing did not finish")

        assertTrue(fakeCall.isCanceled(), "the call was not cancelled during parsing")
    }

    @Test
    fun `response is closed when cancellation prevents resumed delivery`() {
        val harness = AwaitHarness()

        harness.deliver()
        harness.deferred.cancel()
        harness.drain()

        assertTrue(harness.deferred.isCancelled, "the waiting coroutine was not cancelled")
        assertEquals(
            1,
            harness.fakeCall.body.closeCount
                .get(),
            "the undelivered response was not closed exactly once",
        )
    }

    @Test
    fun `response is closed when the waiter is cancelled before the response arrives`() {
        val harness = AwaitHarness()

        harness.deferred.cancel()
        harness.drain()
        harness.deliver()
        harness.drain()

        assertTrue(harness.deferred.isCancelled, "the waiting coroutine was not cancelled")
        assertEquals(
            1,
            harness.fakeCall.body.closeCount
                .get(),
            "the response arriving after cancellation was not closed exactly once",
        )
    }

    @Test
    fun `response is not closed when it is delivered normally`() {
        val harness = AwaitHarness()

        harness.deliver()
        harness.drain()

        assertEquals(
            0,
            harness.fakeCall.body.closeCount
                .get(),
            "a delivered response was closed",
        )
        val response = runBlocking { harness.deferred.await() }
        assertEquals("hello", response.body.string())
    }

    private class AwaitHarness {
        val dispatcher = ManualDispatcher()
        val fakeCall = FakeEnqueueCall()
        val deferred = CoroutineScope(dispatcher).async { fakeCall.await() }

        init {
            dispatcher.runAll()
        }

        fun deliver() = fakeCall.deliver(fakeCall.response)

        fun drain() = dispatcher.runAll()
    }

    private class ManualDispatcher : CoroutineDispatcher() {
        private val queue = ArrayDeque<Runnable>()

        override fun dispatch(
            context: CoroutineContext,
            block: Runnable,
        ) {
            synchronized(queue) { queue.add(block) }
        }

        fun runAll() {
            while (true) {
                val block =
                    synchronized(queue) {
                        if (queue.isEmpty()) null else queue.removeFirst()
                    } ?: break
                block.run()
            }
        }
    }

    private class TrackingBody : ResponseBody() {
        val closeCount = AtomicInteger(0)
        private val buffer = Buffer().writeUtf8("hello")

        override fun contentType(): MediaType = "text/plain".toMediaType()

        override fun contentLength(): Long = 5

        override fun source(): BufferedSource = buffer

        override fun close() {
            closeCount.incrementAndGet()
        }
    }

    private class FakeEnqueueCall : Call {
        val body = TrackingBody()
        private val cancelled = AtomicBoolean(false)
        private val executed = AtomicBoolean(false)
        private var callback: Callback? = null
        private val requestObject = Request.Builder().url("https://example.test/").build()
        val response =
            Response
                .Builder()
                .request(requestObject)
                .protocol(Protocol.HTTP_1_1)
                .code(200)
                .message("OK")
                .body(body)
                .build()

        fun deliver(response: Response) {
            requireNotNull(callback) { "enqueue was not called" }.onResponse(this, response)
        }

        override fun request(): Request = requestObject

        override fun execute(): Response = error("execute is not used")

        override fun enqueue(responseCallback: Callback) {
            callback = responseCallback
        }

        override fun cancel() {
            cancelled.set(true)
        }

        override fun isExecuted(): Boolean = executed.get()

        override fun isCanceled(): Boolean = cancelled.get()

        override fun timeout(): Timeout = Timeout.NONE

        override fun addEventListener(eventListener: EventListener): Unit = Unit

        override fun <T : Any> tag(type: KClass<T>): T? = null

        override fun <T> tag(type: Class<out T>): T? = null

        override fun <T : Any> tag(
            type: KClass<T>,
            computeIfAbsent: () -> T,
        ): T = computeIfAbsent()

        override fun <T : Any> tag(
            type: Class<T>,
            computeIfAbsent: () -> T,
        ): T = computeIfAbsent()

        override fun clone(): Call = this
    }

    private class CountingBody : ResponseBody() {
        val closeCount = AtomicInteger(0)
        val closed = CountDownLatch(1)

        override fun contentType() = "text/plain".toMediaType()

        override fun contentLength(): Long = 5L

        override fun source(): BufferedSource = Buffer().writeUtf8("hello")

        override fun close() {
            closeCount.incrementAndGet()
            closed.countDown()
        }
    }

    @Test
    fun `a response discarded after cancellation is closed exactly once`() {
        val body = CountingBody()
        val fakeCall =
            FakeCall(
                blocking = true,
                returnsResponseAfterCancel = true,
                responseBody = body,
            )
        val delivered = mutableListOf<Response>()
        var failure: Throwable? = null

        val subscription =
            fakeCall
                .asObservable()
                .subscribeOn(Schedulers.newThread())
                .subscribe(
                    { delivered += it },
                    { failure = it },
                    {},
                )

        assertTrue(fakeCall.started.await(5, TimeUnit.SECONDS), "the call did not start")
        subscription.unsubscribe()
        assertTrue(fakeCall.finished.await(5, TimeUnit.SECONDS), "the call did not finish")

        assertTrue(body.closed.await(5, TimeUnit.SECONDS), "the discarded response was not closed")
        assertTrue(delivered.isEmpty(), "a response was delivered after cancellation")
        assertNull(failure)
        assertEquals(1, body.closeCount.get(), "the discarded response was not closed exactly once")
    }

    private class FakeCall(
        private val blocking: Boolean,
        private val returnsResponseAfterCancel: Boolean = false,
        responseBody: ResponseBody = "hello".toResponseBody("text/plain".toMediaType()),
    ) : Call {
        private val cancelled = AtomicBoolean(false)
        private val executed = AtomicBoolean(false)
        private val released = CountDownLatch(1)
        val started = CountDownLatch(1)
        val finished = CountDownLatch(1)
        private val requestObject = Request.Builder().url("https://example.test/").build()
        private val responseObject =
            Response
                .Builder()
                .request(requestObject)
                .protocol(Protocol.HTTP_1_1)
                .code(200)
                .message("OK")
                .body(responseBody)
                .build()

        override fun request(): Request = requestObject

        private fun awaitRelease() {
            var latchReleased = false
            var waiting = true
            while (waiting) {
                try {
                    latchReleased = released.await(10, TimeUnit.SECONDS)
                    waiting = false
                } catch (error: InterruptedException) {
                    // Unsubscribing may interrupt this thread; only cancellation releases the call.
                    latchReleased = released.count == 0L
                    waiting = !latchReleased
                }
            }
        }

        override fun execute(): Response {
            executed.set(true)
            started.countDown()
            try {
                if (blocking) {
                    awaitRelease()
                    if (cancelled.get() && !returnsResponseAfterCancel) {
                        throw IOException("Canceled")
                    }
                }
                return responseObject
            } finally {
                finished.countDown()
            }
        }

        override fun enqueue(responseCallback: Callback): Unit = error("enqueue is not used")

        override fun cancel() {
            cancelled.set(true)
            released.countDown()
        }

        override fun isExecuted(): Boolean = executed.get()

        override fun isCanceled(): Boolean = cancelled.get()

        override fun timeout(): Timeout = Timeout.NONE

        override fun addEventListener(eventListener: EventListener): Unit = Unit

        override fun <T : Any> tag(type: KClass<T>): T? = null

        override fun <T> tag(type: Class<out T>): T? = null

        override fun <T : Any> tag(
            type: KClass<T>,
            computeIfAbsent: () -> T,
        ): T = computeIfAbsent()

        override fun <T : Any> tag(
            type: Class<T>,
            computeIfAbsent: () -> T,
        ): T = computeIfAbsent()

        override fun clone(): Call = this
    }
}
