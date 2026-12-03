package app.hisyocode.phone

import android.content.ContentResolver
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.net.Uri
import android.util.Base64
import java.io.ByteArrayOutputStream
import org.json.JSONArray
import org.json.JSONObject

private const val TEXT_LIMIT = 200_000
private const val IMAGE_SIDE = 1800

/** 共有されたもの。テキストと、画像・テキストファイルの URI。 */
class Shared(val text: String, val uris: List<Uri>)

private fun textPart(text: String) = JSONObject().put("type", "text").put("text", text)

private fun readBytes(resolver: ContentResolver, uri: Uri, name: String): ByteArray = try {
    resolver.openInputStream(uri)?.use { it.readBytes() }
} catch (_: java.io.IOException) {
    null
} catch (_: SecurityException) {
    null
} ?: throw RemoteException("$name は添付できませんでした")

private fun imagePart(resolver: ContentResolver, uri: Uri): JSONObject {
    val bytes = readBytes(resolver, uri, "画像")
    val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
    BitmapFactory.decodeByteArray(bytes, 0, bytes.size, bounds)
    var sample = 1
    while (maxOf(bounds.outWidth, bounds.outHeight) / sample > IMAGE_SIDE * 2) sample *= 2
    val decoded = BitmapFactory.decodeByteArray(bytes, 0, bytes.size, BitmapFactory.Options().apply { inSampleSize = sample })
        ?: throw RemoteException("画像を読めません")
    val scale = minOf(1f, IMAGE_SIDE.toFloat() / maxOf(decoded.width, decoded.height))
    val scaled = if (scale < 1f) {
        Bitmap.createScaledBitmap(decoded, (decoded.width * scale).toInt().coerceAtLeast(1), (decoded.height * scale).toInt().coerceAtLeast(1), true)
    } else {
        decoded
    }
    val out = ByteArrayOutputStream()
    scaled.compress(Bitmap.CompressFormat.JPEG, 80, out)
    return JSONObject().put("type", "image").put("name", "photo.jpg")
        .put("dataBase64", Base64.encodeToString(out.toByteArray(), Base64.NO_WRAP))
}

private fun filePart(resolver: ContentResolver, uri: Uri): JSONObject {
    val name = uri.lastPathSegment?.substringAfterLast('/') ?: "ファイル"
    val bytes = readBytes(resolver, uri, name)
    if (bytes.size > TEXT_LIMIT || bytes.contains(0)) throw RemoteException("$name は添付できませんでした")
    val text = try {
        Charsets.UTF_8.newDecoder().decode(java.nio.ByteBuffer.wrap(bytes)).toString()
    } catch (_: java.nio.charset.CharacterCodingException) {
        throw RemoteException("$name は添付できませんでした")
    }
    return textPart("$name\n```\n$text\n```")
}

/** 送信本文の parts。画像は 4 枚まで。 */
fun promptParts(resolver: ContentResolver, shared: Shared): JSONArray {
    val images = shared.uris.filter { (resolver.getType(it) ?: "").startsWith("image/") }
    if (images.size > 4) throw RemoteException("写真は 4 枚までです")
    val parts = JSONArray()
    if (shared.text.isNotBlank()) parts.put(textPart(shared.text))
    shared.uris.filterNot { it in images }.forEach { parts.put(filePart(resolver, it)) }
    images.forEach { parts.put(imagePart(resolver, it)) }
    return parts
}
