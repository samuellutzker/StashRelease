package com.stashapp.sync

import android.content.Context
import java.security.MessageDigest

object SyncSettings {
    private const val PREFS = "stash_sync_prefs"
    private const val KEY_ENABLED = "sync_enabled"
    private const val KEY_HOST = "sync_host"
    private const val KEY_PORT = "sync_port"
    private const val KEY_PASSWORD_HASH = "sync_password_hash"
    private const val KEY_DOWNLOAD_ALL = "download_all_on_sync"
    private const val KEY_USE_TLS = "use_tls"
    private const val KEY_CERT_FINGERPRINT = "cert_fingerprint"
    private const val KEY_SCRAM_REQUIRED = "scram_required"
    private const val KEY_SCRAM_SALTED = "scram_salted"   // "<salt>|<iterations>|<hex SaltedPassword>"

    private fun prefs(ctx: Context) = ctx.getSharedPreferences(PREFS, Context.MODE_PRIVATE)

    fun isUseTls(ctx: Context) = prefs(ctx).getBoolean(KEY_USE_TLS, true)

    /** Pinned server-certificate SHA-256 (uppercase colon-separated), or "" until trust-on-first-use. */
    fun getCertFingerprint(ctx: Context) = prefs(ctx).getString(KEY_CERT_FINGERPRINT, "") ?: ""

    fun setCertFingerprint(ctx: Context, fingerprint: String) =
        prefs(ctx).edit().putString(KEY_CERT_FINGERPRINT, fingerprint).apply()

    fun isEnabled(ctx: Context) =
        ctx.getSharedPreferences(PREFS, Context.MODE_PRIVATE).getBoolean(KEY_ENABLED, false)

    fun getHost(ctx: Context) =
        ctx.getSharedPreferences(PREFS, Context.MODE_PRIVATE).getString(KEY_HOST, "") ?: ""

    fun getPort(ctx: Context) =
        ctx.getSharedPreferences(PREFS, Context.MODE_PRIVATE).getInt(KEY_PORT, 9876)

    fun getPasswordHash(ctx: Context) =
        ctx.getSharedPreferences(PREFS, Context.MODE_PRIVATE).getString(KEY_PASSWORD_HASH, "") ?: ""

    /**
     * Set once this server has completed a SCRAM login with a valid server signature. From then on
     * we refuse to fall back to the legacy (replayable) login with it. Reset when the server or
     * password changes.
     */
    fun isScramRequired(ctx: Context) = prefs(ctx).getBoolean(KEY_SCRAM_REQUIRED, false)

    fun setScramRequired(ctx: Context) = prefs(ctx).edit().putBoolean(KEY_SCRAM_REQUIRED, true).apply()

    /** Cached SaltedPassword for these SCRAM params (PBKDF2 is slow by design). */
    fun getScramSalted(ctx: Context, p: Scram.Params): ByteArray? {
        val parts = (prefs(ctx).getString(KEY_SCRAM_SALTED, "") ?: "").split("|")
        if (parts.size != 3 || parts[0] != p.salt || parts[1] != p.iterations.toString()) return null
        return runCatching { parts[2].chunked(2).map { it.toInt(16).toByte() }.toByteArray() }.getOrNull()
    }

    fun setScramSalted(ctx: Context, p: Scram.Params, salted: ByteArray) =
        prefs(ctx).edit()
            .putString(KEY_SCRAM_SALTED, "${p.salt}|${p.iterations}|${salted.joinToString("") { "%02x".format(it) }}")
            .apply()

    fun isDownloadAllOnSync(ctx: Context) =
        ctx.getSharedPreferences(PREFS, Context.MODE_PRIVATE).getBoolean(KEY_DOWNLOAD_ALL, false)

    /** [passwordEntered]: the user typed the password again — also forgets learned SCRAM state
     *  (the way out if the server was reinstalled and no longer offers SCRAM). */
    fun save(ctx: Context, enabled: Boolean, host: String, port: Int, passwordHash: String,
             downloadAllOnSync: Boolean, useTls: Boolean, passwordEntered: Boolean = false) {
        // Changing the TLS toggle invalidates any previously pinned cert (different server identity).
        // A different server or password invalidates the SCRAM state learned for the old one.
        val p = prefs(ctx)
        val sameServer = p.getString(KEY_HOST, "") == host && p.getInt(KEY_PORT, 9876) == port &&
            p.getString(KEY_PASSWORD_HASH, "") == passwordHash
        val e = p.edit()
            .putBoolean(KEY_ENABLED, enabled)
            .putString(KEY_HOST, host)
            .putInt(KEY_PORT, port)
            .putString(KEY_PASSWORD_HASH, passwordHash)
            .putBoolean(KEY_DOWNLOAD_ALL, downloadAllOnSync)
            .putBoolean(KEY_USE_TLS, useTls)
        if (!useTls) e.putString(KEY_CERT_FINGERPRINT, "")
        if (!sameServer || passwordEntered) e.remove(KEY_SCRAM_REQUIRED).remove(KEY_SCRAM_SALTED)
        e.apply()
    }

    fun isConfigured(ctx: Context) = isEnabled(ctx) && getHost(ctx).isNotBlank() && getPasswordHash(ctx).isNotBlank()

    fun hashPassword(password: String): String {
        val bytes = MessageDigest.getInstance("SHA-256").digest(password.toByteArray())
        return bytes.joinToString("") { "%02x".format(it) }
    }
}
