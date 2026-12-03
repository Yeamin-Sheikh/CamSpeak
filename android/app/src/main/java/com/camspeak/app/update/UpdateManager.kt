package com.camspeak.app.update

import android.content.Context
import android.content.Intent
import androidx.core.content.FileProvider
import com.camspeak.app.BuildConfig
import org.json.JSONObject
import java.io.File
import java.io.FileOutputStream
import java.net.HttpURLConnection
import java.net.URL
import java.security.MessageDigest

data class UpdateInfo(
    val currentVersion: String,
    val latestVersion: String,
    val updateAvailable: Boolean,
    val notes: String,
    val downloadUrl: String,
    val sha256: String,
    val sizeBytes: Long,
)

/**
 * HTTPS-only Cloudflare release checker and SHA-256 verified APK updater.
 * Rejects non-HTTPS URLs and deletes any downloaded APK whose SHA-256 hash does not match.
 */
object UpdateManager {
    const val MANIFEST_URL = "https://camspeak.sheikhtech.workers.dev/latest.json"
    private const val MAX_APK_BYTES = 120L * 1024L * 1024L

    fun isNewerVersion(remote: String, current: String): Boolean {
        val parse: (String) -> List<Int> = { s ->
            s.trim().removePrefix("v").split(".").map { part ->
                part.takeWhile { it.isDigit() }.toIntOrNull() ?: 0
            }
        }
        val r = parse(remote)
        val c = parse(current)
        val n = maxOf(r.size, c.size)
        for (i in 0 until n) {
            val rv = r.getOrElse(i) { 0 }
            val cv = c.getOrElse(i) { 0 }
            if (rv != cv) return rv > cv
        }
        return false
    }

    fun checkForUpdate(): Result<UpdateInfo> {
        var lastErr: Exception? = null
        // Retry once cleanly to handle transient IPv6-to-IPv4 DNS fallback or Wi-Fi streaming contention.
        for (attempt in 1..2) {
            try {
                val conn = (URL(MANIFEST_URL).openConnection() as HttpURLConnection).apply {
                    requestMethod = "GET"
                    connectTimeout = 15000
                    readTimeout = 15000
                    setRequestProperty("User-Agent", "CamSpeak-Android/${BuildConfig.VERSION_NAME}")
                }
                val code = conn.responseCode
                if (code !in 200..299) {
                    conn.disconnect()
                    return Result.failure(IllegalStateException("Cloudflare returned HTTP $code"))
                }
                val body = conn.inputStream.bufferedReader().use { it.readText() }
                conn.disconnect()

                val json = JSONObject(body)
                val latest = json.optString("version", "").ifBlank {
                    return Result.failure(IllegalStateException("Manifest missing version field"))
                }
                val notes = json.optString("notes", "")
                val androidObj = json.optJSONObject("android")
                    ?: return Result.failure(IllegalStateException("Manifest missing android release entry"))
                val dlUrl = androidObj.optString("url", "")
                val sha = androidObj.optString("sha256", "").lowercase()
                val size = androidObj.optLong("size_bytes", 0L)

                if (!dlUrl.startsWith("https://")) {
                    return Result.failure(SecurityException("Blocked non-HTTPS update download URL"))
                }

                return Result.success(
                    UpdateInfo(
                        currentVersion = BuildConfig.VERSION_NAME,
                        latestVersion = latest,
                        updateAvailable = isNewerVersion(latest, BuildConfig.VERSION_NAME),
                        notes = notes,
                        downloadUrl = dlUrl,
                        sha256 = sha,
                        sizeBytes = size,
                    )
                )
            } catch (e: Exception) {
                lastErr = e
                if (attempt == 1) {
                    try {
                        Thread.sleep(800)
                    } catch (_: InterruptedException) {
                    }
                }
            }
        }
        return Result.failure(lastErr ?: IllegalStateException("Update check timed out"))
    }

    /**
     * Deletes any downloaded CamSpeak APK update files left in app storage so repeated updates
     * never accumulate clutter on the user's phone.
     */
    fun cleanupOldUpdates(context: Context, keepFileName: String? = null) {
        val dirs = listOfNotNull(
            context.getExternalFilesDir(null)?.let { File(it, "updates") },
            File(context.cacheDir, "updates"),
        )
        for (dir in dirs) {
            if (!dir.exists() || !dir.isDirectory) continue
            dir.listFiles()?.forEach { file ->
                if (file.isFile &&
                    file.name.startsWith("CamSpeak-Android-") &&
                    file.name.endsWith(".apk", ignoreCase = true) &&
                    file.name != keepFileName
                ) {
                    try {
                        file.delete()
                    } catch (_: Exception) {
                    }
                }
            }
        }
    }

    fun downloadAndPromptInstall(context: Context, info: UpdateInfo): Result<String> {
        if (!info.downloadUrl.startsWith("https://")) {
            return Result.failure(SecurityException("Only HTTPS update downloads are allowed"))
        }
        val expected = info.sha256.trim().lowercase()
        if (expected.length != 64 || !expected.all { it in '0'..'9' || it in 'a'..'f' }) {
            return Result.failure(SecurityException("Manifest missing valid SHA-256 digest"))
        }

        // Remove older APKs before downloading the new release so at most one APK exists during install.
        cleanupOldUpdates(context)

        val dir = File(context.getExternalFilesDir(null) ?: context.cacheDir, "updates").apply {
            mkdirs()
        }
        val safeVer = info.latestVersion.filter { it.isLetterOrDigit() || it == '.' || it == '-' }
        val apkFile = File(dir, "CamSpeak-Android-$safeVer.apk")

        return try {
            val conn = (URL(info.downloadUrl).openConnection() as HttpURLConnection).apply {
                requestMethod = "GET"
                instanceFollowRedirects = true
                connectTimeout = 10000
                readTimeout = 60000
                setRequestProperty("User-Agent", "CamSpeak-Android/${BuildConfig.VERSION_NAME}")
            }
            val code = conn.responseCode
            if (code !in 200..299) {
                return Result.failure(IllegalStateException("Download failed with HTTP $code"))
            }

            val digest = MessageDigest.getInstance("SHA-256")
            var total = 0L
            conn.inputStream.use { input ->
                FileOutputStream(apkFile).use { output ->
                    val buf = ByteArray(32 * 1024)
                    while (true) {
                        val n = input.read(buf)
                        if (n <= 0) break
                        total += n
                        if (total > MAX_APK_BYTES) {
                            throw SecurityException("Update exceeded safety size limit")
                        }
                        digest.update(buf, 0, n)
                        output.write(buf, 0, n)
                    }
                }
            }
            conn.disconnect()

            val actual = digest.digest().joinToString("") { "%02x".format(it) }
            if (actual != expected) {
                apkFile.delete()
                return Result.failure(
                    SecurityException("SHA-256 mismatch (expected $expected, got $actual)")
                )
            }

            val uri = FileProvider.getUriForFile(
                context,
                "${context.packageName}.fileprovider",
                apkFile,
            )
            val installIntent = Intent(Intent.ACTION_VIEW).apply {
                setDataAndType(uri, "application/vnd.android.package-archive")
                addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_GRANT_READ_URI_PERMISSION)
            }
            context.startActivity(installIntent)
            Result.success("Verified SHA-256 and opened CamSpeak v${info.latestVersion} installer.")
        } catch (e: Exception) {
            apkFile.delete()
            Result.failure(e)
        }
    }
}
