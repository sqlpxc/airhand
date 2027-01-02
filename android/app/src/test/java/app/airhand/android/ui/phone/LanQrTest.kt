package app.airhand.android.ui.phone

import app.airhand.android.data.Lan
import com.google.zxing.BinaryBitmap
import com.google.zxing.RGBLuminanceSource
import com.google.zxing.common.HybridBinarizer
import com.google.zxing.qrcode.QRCodeReader
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class LanQrTest {
    @Test fun actualQrRoundTripsOfflineWithOnlyTheAddress() {
        for (address in listOf(
            "192.168.1.2:4434", "100.101.102.103:4434", "[fd00::1]:4434", "[fdff:abcd:ef12:3456:7890:aaaa:1111:2222]:65535",
        )) {
            val matrix = lanQrMatrix(address)
            val scale = 7
            val width = matrix.width * scale
            val pixels = IntArray(width * width) {
                if (matrix[(it % width) / scale, (it / width) / scale]) 0xff000000.toInt() else 0xffffffff.toInt()
            }
            val bitmap = BinaryBitmap(HybridBinarizer(RGBLuminanceSource(width, width, pixels)))
            val payload = QRCodeReader().decode(bitmap).text
            assertEquals("airhand://lan/$address", payload)
            assertEquals(address, Lan.scan(payload))
        }
        assertTrue(runCatching { lanQrMatrix("192.168.1.2:4434?pairing=123456") }.isFailure)
    }

    @Test fun scannerRequiresTheExactAddressOnlyFormat() {
        val url = "airhand://lan/192.168.1.2:4434"
        for (payload in listOf(
            "192.168.1.2:4434", "airhand://lan/192.168.1.2", "https://lan/192.168.1.2:4434", "AIRHAND://lan/192.168.1.2:4434",
            "airhand://lan/[fd00::1]%3A4434", "airhand://lan/host.local:4434", "airhand://lan/8.8.8.8:4434",
            "airhand://lan/123456", "$url/", "$url?pin=123456", "$url#token", " $url", "$url\n", "$url\u0000",
        )) assertNull(payload, Lan.scan(payload))
    }
}
