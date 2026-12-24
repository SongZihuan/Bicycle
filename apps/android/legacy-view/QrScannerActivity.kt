package dev.bicycle.app

import android.Manifest
import android.app.Activity
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.Color
import android.graphics.ImageFormat
import android.graphics.SurfaceTexture
import android.hardware.camera2.CameraCaptureSession
import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraDevice
import android.hardware.camera2.CameraManager
import android.media.ImageReader
import android.os.Bundle
import android.os.Handler
import android.os.HandlerThread
import android.util.Log
import android.view.Gravity
import android.view.Surface
import android.view.TextureView
import android.widget.FrameLayout
import android.widget.TextView
import com.google.zxing.BarcodeFormat
import com.google.zxing.BinaryBitmap
import com.google.zxing.DecodeHintType
import com.google.zxing.NotFoundException
import com.google.zxing.PlanarYUVLuminanceSource
import com.google.zxing.common.HybridBinarizer
import com.google.zxing.qrcode.QRCodeReader
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Full-screen QR scanner (Camera2 preview + zxing decoding).
 *
 * Returns the decoded text in [EXTRA_QR] with `RESULT_OK`. It is deliberately
 * dependency-light: only zxing's pure-Java core is used, no camera library.
 */
class QrScannerActivity : Activity() {
    companion object {
        const val EXTRA_QR = "qr"
        private const val TAG = "QrScanner"
        private const val REQUEST_CAMERA = 10
    }

    private lateinit var textureView: TextureView
    private var cameraDevice: CameraDevice? = null
    private var captureSession: CameraCaptureSession? = null
    private var imageReader: ImageReader? = null
    private var backgroundThread: HandlerThread? = null
    private var backgroundHandler: Handler? = null
    private var captureWidth = 1280
    private var captureHeight = 720

    private val decoding = AtomicBoolean(false)
    private val reader = QRCodeReader()
    private val hints = mapOf<DecodeHintType, Any>(
        DecodeHintType.POSSIBLE_FORMATS to listOf(BarcodeFormat.QR_CODE),
        DecodeHintType.TRY_HARDER to true,
    )

    @Volatile
    private var delivered = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        textureView = TextureView(this).apply {
            surfaceTextureListener = surfaceListener
        }
        val hint = TextView(this).apply {
            text = "将 PC 端配对二维码放入取景框"
            setTextColor(Color.WHITE)
            textSize = 16f
            gravity = Gravity.CENTER
            setShadowLayer(4f, 0f, 0f, Color.BLACK)
        }
        val root = FrameLayout(this).apply {
            setBackgroundColor(Color.BLACK)
            addView(
                textureView,
                FrameLayout.LayoutParams(
                    FrameLayout.LayoutParams.MATCH_PARENT,
                    FrameLayout.LayoutParams.MATCH_PARENT,
                ),
            )
            addView(
                hint,
                FrameLayout.LayoutParams(
                    FrameLayout.LayoutParams.MATCH_PARENT,
                    FrameLayout.LayoutParams.WRAP_CONTENT,
                    Gravity.TOP,
                ).apply { topMargin = 96 },
            )
        }
        setContentView(root)
        startBackgroundThread()

        if (checkSelfPermission(Manifest.permission.CAMERA) != PackageManager.PERMISSION_GRANTED) {
            requestPermissions(arrayOf(Manifest.permission.CAMERA), REQUEST_CAMERA)
        }
    }

    private val surfaceListener = object : TextureView.SurfaceTextureListener {
        override fun onSurfaceTextureAvailable(surface: SurfaceTexture, width: Int, height: Int) {
            if (hasCameraPermission()) {
                openCamera()
            }
        }

        override fun onSurfaceTextureSizeChanged(surface: SurfaceTexture, width: Int, height: Int) {}

        override fun onSurfaceTextureDestroyed(surface: SurfaceTexture): Boolean {
            closeCamera()
            return true
        }

        override fun onSurfaceTextureUpdated(surface: SurfaceTexture) {}
    }

    override fun onRequestPermissionsResult(
        requestCode: Int,
        permissions: Array<out String>,
        grantResults: IntArray,
    ) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        if (requestCode != REQUEST_CAMERA) return
        if (grantResults.firstOrNull() == PackageManager.PERMISSION_GRANTED) {
            if (textureView.isAvailable) openCamera()
        } else {
            Log.w(TAG, "camera permission denied")
            finish()
        }
    }

    private fun hasCameraPermission(): Boolean =
        checkSelfPermission(Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED

    private fun startBackgroundThread() {
        backgroundThread = HandlerThread("qr-camera").also { it.start() }
        backgroundHandler = Handler(backgroundThread!!.looper)
    }

    private fun stopBackgroundThread() {
        backgroundThread?.quitSafely()
        runCatching { backgroundThread?.join() }
        backgroundThread = null
        backgroundHandler = null
    }

    private fun openCamera() {
        if (cameraDevice != null) return
        val manager = getSystemService(Context.CAMERA_SERVICE) as CameraManager
        val cameraId = manager.cameraIdList.firstOrNull { id ->
            manager.getCameraCharacteristics(id).get(CameraCharacteristics.LENS_FACING) ==
                CameraCharacteristics.LENS_FACING_BACK
        } ?: manager.cameraIdList.firstOrNull()

        if (cameraId == null) {
            Log.w(TAG, "no camera available")
            finish()
            return
        }

        val characteristics = manager.getCameraCharacteristics(cameraId)
        val streamMap = characteristics.get(CameraCharacteristics.SCALER_STREAM_CONFIGURATION_MAP)
        val sizes = streamMap?.getOutputSizes(ImageFormat.YUV_420_888).orEmpty()
        sizes
            .filter { it.width <= 1280 && it.height <= 720 }
            .maxByOrNull { it.width * it.height }
            ?.let {
                captureWidth = it.width
                captureHeight = it.height
            }

        if (!hasCameraPermission()) return
        manager.openCamera(cameraId, deviceCallback, backgroundHandler)
    }

    private val deviceCallback = object : CameraDevice.StateCallback() {
        override fun onOpened(camera: CameraDevice) {
            cameraDevice = camera
            startPreview(camera)
        }

        override fun onDisconnected(camera: CameraDevice) {
            camera.close()
            cameraDevice = null
        }

        override fun onError(camera: CameraDevice, error: Int) {
            Log.e(TAG, "camera error $error")
            camera.close()
            cameraDevice = null
        }
    }

    private fun startPreview(camera: CameraDevice) {
        val texture = textureView.surfaceTexture ?: return
        texture.setDefaultBufferSize(captureWidth, captureHeight)
        val previewSurface = Surface(texture)

        val reader = ImageReader
            .newInstance(captureWidth, captureHeight, ImageFormat.YUV_420_888, 2)
            .apply {
                setOnImageAvailableListener({ source ->
                    val image = source.acquireLatestImage() ?: return@setOnImageAvailableListener
                    try {
                        decode(image.planes[0].buffer, image.width, image.height, image.planes[0].rowStride)
                    } finally {
                        image.close()
                    }
                }, backgroundHandler)
            }
        imageReader = reader

        val request = camera.createCaptureRequest(CameraDevice.TEMPLATE_PREVIEW).apply {
            addTarget(previewSurface)
            addTarget(reader.surface)
            set(
                android.hardware.camera2.CaptureRequest.CONTROL_AF_MODE,
                android.hardware.camera2.CaptureRequest.CONTROL_AF_MODE_CONTINUOUS_PICTURE,
            )
        }

        camera.createCaptureSession(
            listOf(previewSurface, reader.surface),
            object : CameraCaptureSession.StateCallback() {
                override fun onConfigured(session: CameraCaptureSession) {
                    if (cameraDevice == null) return
                    captureSession = session
                    runCatching {
                        session.setRepeatingRequest(request.build(), null, backgroundHandler)
                    }.onFailure { Log.e(TAG, "preview failed", it) }
                }

                override fun onConfigureFailed(session: CameraCaptureSession) {
                    Log.e(TAG, "capture session failed")
                }
            },
            backgroundHandler,
        )
    }

    /** Decode one YUV frame; only one decode runs at a time. */
    private fun decode(buffer: java.nio.ByteBuffer, width: Int, height: Int, rowStride: Int) {
        if (delivered || !decoding.compareAndSet(false, true)) return
        try {
            val raw = ByteArray(buffer.remaining())
            buffer.get(raw)
            val luminance = ByteArray(width * height)
            for (y in 0 until height) {
                val src = y * rowStride
                val copy = minOf(width, raw.size - src)
                if (copy > 0) {
                    System.arraycopy(raw, src, luminance, y * width, copy)
                }
            }
            val source = PlanarYUVLuminanceSource(
                luminance, width, height, 0, 0, width, height, false,
            )
            val result = reader.decode(BinaryBitmap(HybridBinarizer(source)), hints)
            delivered = true
            runOnUiThread {
                setResult(RESULT_OK, Intent().putExtra(EXTRA_QR, result.text))
                finish()
            }
        } catch (_: NotFoundException) {
            // No QR in this frame; keep scanning.
        } catch (err: Exception) {
            Log.w(TAG, "decode failed", err)
        } finally {
            decoding.set(false)
        }
    }

    private fun closeCamera() {
        captureSession?.close()
        captureSession = null
        cameraDevice?.close()
        cameraDevice = null
        imageReader?.close()
        imageReader = null
    }

    override fun onDestroy() {
        closeCamera()
        stopBackgroundThread()
        super.onDestroy()
    }
}
