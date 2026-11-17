package com.yunx.app.data.download

import kotlinx.coroutines.runBlocking
import okhttp3.OkHttpClient
import okhttp3.Request
import org.json.JSONObject
import org.junit.jupiter.api.Assumptions.assumeTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.TestInfo
import java.io.File
import java.util.concurrent.TimeUnit

/**
 * 真实网络集成测试：复现《周興嗣 千字文（2026重製版）》(BV1UQTJ69EK8) 的
 * 「合轨异常：样本读取越界 offset=8289386」。
 *
 * 现场日志（~/.yunx-wails/files/yunx-desktop.log）证据链：
 * - 其他视频（id=22~29，含 1080P/720P/480P）合轨全部成功 → 引擎整体健康；
 * - 本视频 1080P(id=30/31/33) 与 720P(id=32) 每次都死在**同一个 offset=8289386**，
 *   跨清晰度、跨 CDN 主机（estgoss/mirrorhw/estghw）完全一致；
 * - 1080P/720P 共用同一条最高码率音轨（30280，114kbps × 579s ≈ 8.29MB），
 *   8289386 ≈ 音轨文件长度 → 病灶在音轨的 moof/trun 解析。
 *
 * 复现路径走匿名 playurl：DASH 音轨与登录态无关（同一内容），且解析器选音轨逻辑一致
 * （maxByOrNull{id} → 30280）。需要登录链路时可设 YUNX_BILI_COOKIE（SESSDATA 等完整 Cookie 头）。
 */
class DashMuxQianziwenTest {

    private val client = OkHttpClient.Builder()
        .connectTimeout(15, TimeUnit.SECONDS)
        .readTimeout(60, TimeUnit.SECONDS)
        .build()

    private val biliCookie = System.getenv("YUNX_BILI_COOKIE") ?: ""

    private fun headers(): Map<String, String> = buildMap {
        put("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36")
        put("Referer", "https://www.bilibili.com/")
        if (biliCookie.isNotBlank()) put("Cookie", biliCookie)
    }

    private fun getJson(url: String): JSONObject {
        val b = Request.Builder().url(url).apply { headers().forEach { (k, v) -> header(k, v) } }.build()
        client.newCall(b).execute().use { resp ->
            check(resp.isSuccessful) { "HTTP ${resp.code}: $url" }
            return JSONObject(resp.body!!.string())
        }
    }

    /** 下载一个 m4s 到本地文件（带 Referer；B 站 CDN 校验来源） */
    private fun download(url: String, to: File) {
        val b = Request.Builder().url(url).apply { headers().forEach { (k, v) -> header(k, v) } }.build()
        client.newCall(b).execute().use { resp ->
            check(resp.isSuccessful) { "下载 HTTP ${resp.code}: ${url.substringBefore('?')}" }
            to.outputStream().use { os -> resp.body!!.byteStream().copyTo(os, 1 shl 16) }
        }
    }

    @Test
    fun muxQianziwenReproducesOutOfBounds(info: TestInfo) = runBlocking {
        val bvid = "BV1UQTJ69EK8"

        // ① cid（pagelist 第一个分 P）
        val pages = getJson("https://api.bilibili.com/x/player/pagelist?bvid=$bvid")
        assumeTrue(pages.optInt("code") == 0, "pagelist 不可用：${pages.optInt("code")}")
        val cid = pages.optJSONArray("data")!!.optJSONObject(0)!!.optLong("cid")

        // ② DASH 分轨（与 BilibiliParser.dashQuality 同参；匿名也可拿到 480P DASH + 全部音轨）
        val play = getJson(
            "https://api.bilibili.com/x/player/playurl?bvid=$bvid&cid=$cid&qn=120&fnval=4048&fnver=0&fourk=1"
        )
        assumeTrue(play.optInt("code") == 0, "playurl 不可用：${play.optString("message")}")
        val dash = play.optJSONObject("data")!!.optJSONObject("dash")!!

        // 挑轨口径对齐 BilibiliParser：视频 AVC 优先取最高档；音轨取 id 最大（码率最高）
        val videos = dash.optJSONArray("video")!!
        val avcPool = (0 until videos.length()).map { videos.optJSONObject(it)!! }
            .filter { it.optInt("codecid") == 7 }.ifEmpty { (0 until videos.length()).map { videos.optJSONObject(it)!! } }
        val bestVideo = avcPool.maxByOrNull { it.optInt("id") }!!
        val audios = dash.optJSONArray("audio")!!
        val bestAudio = (0 until audios.length()).map { audios.optJSONObject(it)!! }.maxByOrNull { it.optInt("id") }!!

        val dir = File(System.getProperty("java.io.tmpdir"), "dashmux-${info.displayName.replace(Regex("[^\\w-]"), "")}")
        dir.mkdirs()
        val videoFile = File(dir, "video.m4s")
        val audioFile = File(dir, "audio.m4s")
        val outFile = File(dir, "out.mp4")

        // ③ 下载两轨（优先非 PCDN 镜像，与 dashPreferredUrl 口径一致）
        download(preferredUrl(bestVideo), videoFile)
        download(preferredUrl(bestAudio), audioFile)
        println("[fixture] 视频 ${videoFile.length()}B（qn=${bestVideo.optInt("id")} ${bestVideo.optString("codecs")}）")
        println("[fixture] 音轨 ${audioFile.length()}B（id=${bestAudio.optInt("id")} ${bestAudio.optString("codecs")}）")

        // ④ 合轨：曾复现「样本读取越界 offset=8289386」（tfhd 0x10/0x20 语义写反），
        //    修复后必须成功——真实 B 站流回归断言。
        val ok = DashMuxer.mux(videoFile, audioFile, outFile) { }
        println("[mux] 结果=$ok out=${if (outFile.isFile) outFile.length() else -1}")
        check(ok) { "合轨失败——两轨文件保留在 $dir 供解析分析" }
    }

    /** baseUrl 优先官方镜像（非 mcdn PCDN），全 PCDN 时回退 baseUrl —— 对齐 dashPreferredUrl */
    private fun preferredUrl(track: JSONObject): String {
        val urls = ArrayList<String>()
        (track.optString("baseUrl").takeIf { it.isNotBlank() })?.let { urls += it }
        for (key in listOf("backupUrl", "backup_url")) {
            val arr = track.optJSONArray(key) ?: continue
            for (i in 0 until arr.length()) urls += arr.optString(i)
        }
        val https = urls.map { if (it.startsWith("//")) "https:$it" else it }
        return https.firstOrNull { !it.substringAfter("://").substringBefore('/').contains("mcdn", true) }
            ?: https.first()
    }
}
