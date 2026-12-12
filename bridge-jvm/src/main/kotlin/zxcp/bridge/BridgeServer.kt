// SPDX-License-Identifier: GPL-3.0-or-later

package zxcp.bridge

import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonElement
import kotlinx.serialization.json.JsonNull
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.buildJsonObject
import java.io.InputStream
import java.io.OutputStream
import java.io.Writer
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicBoolean

/** The frame a finished job should send back to its caller. */
internal sealed interface LaunchOutcome {
    /** The job was cancelled, including work that ignored the cancel. */
    data object Cancelled : LaunchOutcome

    /** The job completed and its result should be sent. */
    data object Succeeded : LaunchOutcome

    /** The job failed with this message. */
    data class Failed(
        val message: String,
    ) : LaunchOutcome
}

/** Decides the response frame for a job outcome and its cancellation state. */
internal fun launchOutcome(
    failure: Throwable?,
    contextActive: Boolean,
): LaunchOutcome =
    when {
        failure is CancellationException || !contextActive -> LaunchOutcome.Cancelled
        failure != null -> LaunchOutcome.Failed(bridgeFailureMessage(failure))
        else -> LaunchOutcome.Succeeded
    }

/** Serves the strict JSON-RPC subset over newline-delimited JSON on stdio. */
class BridgeServer {
    private val json = Json
    private val dispatcher = RpcDispatcher()
    private val writerLock = Any()
    private val jobs = ConcurrentHashMap<Long, Job>()
    private val earlyCancels = ConcurrentHashMap.newKeySet<Long>()

    /** Reads requests until the stream ends. Diagnostics go to stderr, never to stdout. */
    fun serve(
        input: InputStream,
        output: OutputStream,
    ) = runBlocking(Dispatchers.Default) {
        val reader = input.bufferedReader()
        val writer = output.bufferedWriter()
        while (true) {
            val line = reader.readLine() ?: break
            when (val request = parse(line)) {
                is Parsed.Invalid -> {
                    respond(
                        writer,
                        errorFrame(
                            request.id,
                            RpcError.PARSE_ERROR,
                            "invalid JSON frame: ${request.reason}",
                        ),
                    )
                }

                is Parsed.Notification -> {
                    cancelIfRequested(request)
                }

                is Parsed.Request -> {
                    launchJob(writer, request)
                }
            }
        }
    }

    private fun parse(line: String): Parsed =
        if (line.isBlank()) {
            Parsed.Invalid("empty frame")
        } else {
            parseMessage(line)
        }

    private fun parseMessage(line: String): Parsed {
        val parsed = runCatching { json.parseToJsonElement(line) }
        val message = parsed.getOrNull()
        return when {
            // A frame that does not parse cannot supply an id, so its error
            // frame carries null and the client fails its waiters from it.
            message == null -> Parsed.Invalid(parsed.exceptionOrNull()?.message.orEmpty())

            message !is JsonObject -> Parsed.Invalid("frame is not a JSON object")

            else -> parseObject(message)
        }
    }

    private fun parseObject(message: JsonObject): Parsed {
        val method = (message["method"] as? JsonPrimitive)?.takeIf { it.isString }?.content
        val params = message["params"] as? JsonObject
        val idElement =
            message["id"]
                ?: return if (method == null) {
                    Parsed.Invalid("notification has no method")
                } else {
                    Parsed.Notification(method, params)
                }
        val id =
            (idElement as? JsonPrimitive)
                ?.takeIf { !it.isString }
                ?.content
                ?.toLongOrNull()
                ?.takeIf { it >= 0 }
        return when {
            id == null -> Parsed.Invalid("request id must be a non-negative integer")
            method == null -> Parsed.Invalid("request has no method", id)
            else -> Parsed.Request(id, method, params)
        }
    }

    private fun cancelIfRequested(notification: Parsed.Notification) {
        if (notification.method != CANCEL_METHOD) {
            return
        }
        val id =
            notification.params
                ?.get("id")
                ?.let { (it as? JsonPrimitive)?.content }
                ?.toLongOrNull()
                ?.takeIf { it >= 0 }
                ?: return
        val job = jobs.remove(id)
        if (job != null) {
            job.cancel()
        } else {
            // Cancels for finished or never-sent ids have nowhere to go;
            // bound the recorded set so they cannot grow it without limit.
            if (earlyCancels.size >= MAX_EARLY_CANCELS) {
                earlyCancels.clear()
            }
            earlyCancels.add(id)
        }
    }

    private fun CoroutineScope.launchJob(
        writer: Writer,
        request: Parsed.Request,
    ) {
        if (earlyCancels.remove(request.id)) {
            respond(
                writer,
                errorFrame(request.id, RpcError.CANCELLED, "Request cancelled"),
            )
            return
        }
        val responded = AtomicBoolean(false)
        val job =
            launch {
                val outcome = runCatching { dispatcher.dispatch(request.method, request.params) }
                val failure = outcome.exceptionOrNull()
                when (val decision = launchOutcome(failure, currentCoroutineContext().isActive)) {
                    LaunchOutcome.Cancelled -> {
                        responded.set(true)
                        respond(
                            writer,
                            errorFrame(request.id, RpcError.CANCELLED, "Request cancelled"),
                        )
                        if (failure is CancellationException) {
                            throw failure
                        }
                    }

                    is LaunchOutcome.Failed -> {
                        responded.set(true)
                        respond(
                            writer,
                            errorFrame(request.id, RpcError.REQUEST_ERROR, decision.message),
                        )
                    }

                    LaunchOutcome.Succeeded -> {
                        responded.set(true)
                        respond(writer, resultFrame(request.id, outcome.getOrThrow()))
                    }
                }
            }
        jobs[request.id] = job
        job.invokeOnCompletion { cause ->
            jobs.remove(request.id, job)
            earlyCancels.remove(request.id)
            if (cause is CancellationException && !responded.get()) {
                responded.set(true)
                respond(
                    writer,
                    errorFrame(request.id, RpcError.CANCELLED, "Request cancelled"),
                )
            }
        }
    }

    private fun resultFrame(
        id: Long,
        result: JsonElement,
    ): JsonObject =
        buildJsonObject {
            put("jsonrpc", JsonPrimitive("2.0"))
            put("id", JsonPrimitive(id))
            put("result", result)
        }

    private fun errorFrame(
        id: Long?,
        code: Int,
        message: String,
    ): JsonObject =
        buildJsonObject {
            put("jsonrpc", JsonPrimitive("2.0"))
            put("id", id?.let { JsonPrimitive(it) } ?: JsonNull)
            put(
                "error",
                buildJsonObject {
                    put("code", JsonPrimitive(code))
                    put("message", JsonPrimitive(message))
                },
            )
        }

    private fun respond(
        writer: Writer,
        frame: JsonObject,
    ) {
        synchronized(writerLock) {
            writer.write(frame.toString())
            writer.write("\n")
            writer.flush()
        }
    }

    private sealed interface Parsed {
        data class Invalid(
            val reason: String,
            val id: Long? = null,
        ) : Parsed

        data class Notification(
            val method: String?,
            val params: JsonObject?,
        ) : Parsed

        data class Request(
            val id: Long,
            val method: String,
            val params: JsonObject?,
        ) : Parsed
    }

    private companion object {
        const val CANCEL_METHOD = "$/cancelRequest"
        const val MAX_EARLY_CANCELS = 1024
    }
}
