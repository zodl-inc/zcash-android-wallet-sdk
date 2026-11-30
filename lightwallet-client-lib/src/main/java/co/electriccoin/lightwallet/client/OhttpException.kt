package co.electriccoin.lightwallet.client

import java.io.IOException

/**
 * OHTTP transport exception: wraps network errors, HTTP errors from the relay/gateway, and
 * encapsulation/decapsulation failures.
 *
 * @property retryAfterSeconds the delay a 429 answer asked for (`Retry-After`, delay-seconds form)
 */
open class OhttpException(
    message: String,
    val httpStatus: Int? = null,
    cause: Throwable? = null,
    val retryAfterSeconds: Long? = null,
) : IOException(message, cause)

/** The gateway's answer did not open: AEAD, chunk framing or Binary HTTP failure (gRPC `INTERNAL`). */
class OhttpInternalException(
    message: String,
    cause: Throwable? = null,
) : OhttpException(message, null, cause)

/**
 * The sealed request is larger than the relay and the gateway accept, so it was not sent; handled
 * like an outer 413 (gRPC `RESOURCE_EXHAUSTED`).
 */
class OhttpRequestTooLargeException(
    message: String,
    cause: Throwable? = null,
) : OhttpException(message, null, cause)

/**
 * The relay's answer is larger than this client reads (the sealed response cap): a limit of this client,
 * not a failure of the relay, so it does not hold the relay out of the choice.
 */
class OhttpResponseTooLargeException(
    message: String,
    cause: Throwable? = null,
) : OhttpException(message, null, cause)

/**
 * The gateway of the network does not carry the host of the request, so it was not sent, and nothing was
 * reached directly. The host list was refreshed first when that was worthwhile. Not a failure of the
 * connection: another server of the same service may be carried.
 */
class OhttpUnsupportedHostException(
    val host: String,
    message: String = "The OHTTP gateway does not carry this host",
) : OhttpException(message)
