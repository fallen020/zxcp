// SPDX-License-Identifier: GPL-3.0-or-later

package eu.kanade.tachiyomi.network

import kotlinx.coroutines.suspendCancellableCoroutine
import okhttp3.Call
import okhttp3.Callback
import okhttp3.Response
import rx.Observable
import java.io.IOException
import java.util.concurrent.atomic.AtomicBoolean
import kotlin.coroutines.resumeWithException

/**
 * Emits the response of a call on subscription, cloning the call per subscriber.
 * Read the body in `onNext`: `take(1)`/`single()` unsubscribe there and cancel the call,
 * so later reads may fail.
 */
fun Call.asObservable(): Observable<Response> =
    Observable.create(
        { emitter ->
            val call = clone()
            val cancelled = AtomicBoolean(false)
            val delivered = AtomicBoolean(false)
            emitter.setCancellation {
                cancelled.set(true)
                if (!delivered.get()) {
                    call.cancel()
                }
            }
            try {
                val response = call.execute()
                if (!cancelled.get()) {
                    // A directly attached synchronous operator (such as parsing in
                    // HttpSource's map) runs inside onNext, so delivery is complete
                    // only once that call returns. Chains that defer work to another
                    // thread (such as observeOn) are outside this guarantee.
                    emitter.onNext(response)
                    delivered.set(true)
                    emitter.onCompleted()
                } else {
                    response.close()
                }
            } catch (error: Exception) {
                // Errors after dispose/cancel are intentionally dropped: the
                // RxJava emitter is disposed, so no subscriber remains to notify.
                if (!cancelled.get()) {
                    emitter.onError(error)
                }
            }
        },
        rx.Emitter.BackpressureMode.LATEST,
    )

/** Emits a successful response, or fails with the HTTP status code. */
fun Call.asObservableSuccess(): Observable<Response> =
    asObservable().doOnNext { response ->
        if (!response.isSuccessful) {
            response.close()
            throw HttpException(response.code)
        }
    }

/** Awaits the response of a call, cancelling the call when the waiter goes away. */
suspend fun Call.await(): Response =
    suspendCancellableCoroutine { continuation ->
        continuation.invokeOnCancellation { cancel() }
        enqueue(
            object : Callback {
                override fun onFailure(
                    call: Call,
                    e: IOException,
                ) {
                    if (continuation.isActive) {
                        continuation.resumeWithException(e)
                    }
                }

                override fun onResponse(
                    call: Call,
                    response: Response,
                ) {
                    if (continuation.isActive) {
                        continuation.resume(response) { _, resourceToClose, _ ->
                            resourceToClose.close()
                        }
                    } else {
                        response.close()
                    }
                }
            },
        )
    }

/** Awaits a successful response, or fails with the HTTP status code. */
suspend fun Call.awaitSuccess(): Response {
    val response = await()
    if (!response.isSuccessful) {
        response.close()
        throw HttpException(response.code)
    }
    return response
}
