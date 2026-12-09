package com.n42.verifier

import org.json.JSONObject

/**
 * JNI wrapper for the N42 mobile verifier FFI library.
 *
 * Loads `libn42_mobile_ffi.so` and provides Kotlin-friendly methods
 * around the C API defined in `n42_mobile.h`.
 */
class N42Verifier private constructor(private val nativePtr: Long) {

    companion object {
        init {
            System.loadLibrary("n42_mobile_ffi")
        }

        /**
         * Creates a new verifier instance with a BLS12-381 keypair.
         * @param chainId The chain ID (default: 4242 for N42 devnet).
         * @return A new N42Verifier, or null on failure.
         */
        fun create(chainId: Long = 4242L): N42Verifier? {
            val ptr = nativeInit(chainId)
            return if (ptr != 0L) N42Verifier(ptr) else null
        }

        /**
         * Creates a verifier with a persistent key and a durable signed-height record
         * (Light client proof v1, section 5 rule 3). See `n42_verifier_init_with_key`.
         *
         * @param genesisHash 32-byte genesis hash of the chain.
         * @param secretKey 32-byte BLS secret key, created once with [generateSecretKey]
         *   and kept in app-private, Keystore-protected storage.
         * @param recordDir App-private directory excluded from backup
         *   (e.g. `context.noBackupFilesDir.absolutePath`).
         * @return A new N42Verifier, or null on failure; [lastInitError] then gives the reason.
         */
        fun createWithKey(
            chainId: Long,
            genesisHash: ByteArray,
            secretKey: ByteArray,
            recordDir: String,
        ): N42Verifier? {
            val ptr = nativeInitWithKey(chainId, genesisHash, secretKey, recordDir)
            return if (ptr != 0L) N42Verifier(ptr) else null
        }

        /**
         * Why the last [createWithKey] on this thread returned null (0 if it succeeded):
         * -1 invalid argument, -6 record already open, -7 record I/O or record present but
         * unreadable (device still locked: retry later, do not delete the record),
         * -8 invalid secret key, -9 internal, -10 record written in a newer format.
         */
        fun lastInitError(): Int = nativeLastInitError()

        /** Generates a random 32-byte BLS secret key for [createWithKey]. */
        fun generateSecretKey(): ByteArray? = nativeGenerateSecretKey()

        // Native methods (JNI)
        @JvmStatic private external fun nativeInit(chainId: Long): Long
        @JvmStatic private external fun nativeInitWithKey(chainId: Long, genesisHash: ByteArray, secretKey: ByteArray, recordDir: String): Long
        @JvmStatic private external fun nativeLastInitError(): Int
        @JvmStatic private external fun nativeGenerateSecretKey(): ByteArray?
        @JvmStatic private external fun nativeSetSignedFloor(ptr: Long, floor: Long): Int
        @JvmStatic private external fun nativeSignedRecordInfo(ptr: Long): String?
        @JvmStatic private external fun nativeConnect(ptr: Long, host: String, port: Int, certHash: ByteArray): Int
        @JvmStatic private external fun nativePollPacket(ptr: Long, buffer: ByteArray): Int
        @JvmStatic private external fun nativeVerifyAndSend(ptr: Long, data: ByteArray): Int
        @JvmStatic private external fun nativeLastVerifyInfo(ptr: Long): String?
        @JvmStatic private external fun nativeGetPubkey(ptr: Long): ByteArray?
        @JvmStatic private external fun nativeGetStats(ptr: Long): String?
        @JvmStatic private external fun nativeDisconnect(ptr: Long): Int
        @JvmStatic private external fun nativeFree(ptr: Long)
    }

    var isConnected = false
        private set

    /**
     * Connect to a StarHub QUIC server.
     */
    fun connect(host: String, port: Int = 9443, certHash: ByteArray = ByteArray(0)): Boolean {
        android.util.Log.i("N42Verifier", "nativeConnect($host, $port, certHash.size=${certHash.size})")
        val result = nativeConnect(nativePtr, host, port, certHash)
        android.util.Log.i("N42Verifier", "nativeConnect returned: $result")
        isConnected = result == 0
        return isConnected
    }

    /**
     * Poll for the next pending verification packet.
     * @return Packet data, or null if no packet is available.
     */
    fun pollPacket(): ByteArray? {
        val buffer = ByteArray(4 * 1024 * 1024) // 4MB max packet
        val size = nativePollPacket(nativePtr, buffer)
        return when {
            size > 0 -> buffer.copyOf(size)
            else -> null
        }
    }

    /**
     * Verify a packet and send the signed receipt.
     * Returns false also when the signed-height record refuses the block (code 4)
     * or cannot be written (code 5); in both cases nothing was signed.
     * @return true on success.
     */
    fun verifyAndSend(data: ByteArray): Boolean {
        return nativeVerifyAndSend(nativePtr, data) == 0
    }

    /**
     * Restored key only (record missing or corrupt): set signed_floor once; afterwards only
     * heights above it are signed. After a corrupt record this call is required (verifyAndSend
     * fails with code 6 until then) and the floor is never set below the height salvaged from
     * the damaged file.
     *
     * Pass a height that is at least the highest height this key
     * has ever seen or signed, NOT the highest final height (the phone signs before finality).
     * If unknown, pass the current chain tip or higher.
     * @return 0 on success, -1 if floor is negative, -6 if already set or not a restored key,
     *   -7 on I/O failure.
     */
    fun setSignedFloor(floor: Long): Int = nativeSetSignedFloor(nativePtr, floor)

    /** Signed-height record summary (record_id, load, signed_floor, floor_pending, ...). */
    fun signedRecordInfo(): JSONObject? {
        val json = nativeSignedRecordInfo(nativePtr) ?: return null
        return JSONObject(json)
    }

    /**
     * Get the last verification info as a parsed JSON object.
     */
    fun lastVerifyInfo(): JSONObject? {
        val json = nativeLastVerifyInfo(nativePtr) ?: return null
        return JSONObject(json)
    }

    /**
     * Get the BLS12-381 public key (48 bytes).
     */
    fun getPublicKey(): ByteArray? {
        return nativeGetPubkey(nativePtr)
    }

    /**
     * Get the public key as a hex string (for display).
     */
    fun getPublicKeyHex(): String {
        val bytes = getPublicKey() ?: return ""
        return bytes.joinToString("") { "%02x".format(it) }
    }

    /**
     * Get verifier statistics as a parsed JSON object.
     */
    fun getStats(): JSONObject? {
        val json = nativeGetStats(nativePtr) ?: return null
        return JSONObject(json)
    }

    /**
     * Disconnect from the StarHub server.
     */
    fun disconnect(): Boolean {
        val result = nativeDisconnect(nativePtr)
        if (result == 0) isConnected = false
        return result == 0
    }

    /**
     * Release native resources. Must be called when done.
     */
    fun destroy() {
        isConnected = false
        nativeFree(nativePtr)
    }

    protected fun finalize() {
        destroy()
    }
}
