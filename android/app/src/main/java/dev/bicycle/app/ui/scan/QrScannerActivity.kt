package dev.bicycle.app.ui.scan

import android.Manifest
import android.app.Activity
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.ImageFormat
import android.graphics.Paint
import android.graphics.RectF
import android.graphics.SurfaceTexture
import android.graphics.drawable.GradientDrawable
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
import android.view.HapticFeedbackConstants
import android.view.Surface
import android.view.TextureView
import android.view.View
import android.widget.FrameLayout
import android.widget.TextView
import android.widget.Toast
import kotlin.math.min
import kotlin.math.roundToInt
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
    private var cameraId: String? = null
    private var torchOn = false
    private var torchButton: TextView? = null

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
            textSize = 15f
            gravity = Gravity.CENTER
            setShadowLayer(4f, 0f, 0f, Color.BLACK)
            setPadding(dp(64), dp(24), dp(64), 0)
        }
        val close = actionButton("关闭").apply {
            contentDescription = "关闭扫码"
            setOnClickListener { finish() }
        }
        val torch = actionButton("手电筒").apply {
            contentDescription = "切换手电筒"
            setOnClickListener { toggleTorch() }
        }
        torchButton = torch

        val root = FrameLayout(this).apply {
            setBackgroundColor(Color.BLACK)
            addView(
                textureView,
                FrameLayout.LayoutParams(
                    FrameLayout.LayoutParams.MATCH_PARENT,
                    FrameLayout.LayoutParams.MATCH_PARENT,
                ),
            )
            // Dim everything outside the framing square.
            addView(
                ViewfinderOverlay(this@QrScannerActivity),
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
                ),
            )
            addView(
                close,
                FrameLayout.LayoutParams(
                    FrameLayout.LayoutParams.WRAP_CONTENT,
                    FrameLayout.LayoutParams.WRAP_CONTENT,
                    Gravity.TOP or Gravity.END,
                ).apply {
                    topMargin = dp(12)
                    rightMargin = dp(12)
                },
            )
            addView(
                torch,
                FrameLayout.LayoutParams(
                    FrameLayout.LayoutParams.WRAP_CONTENT,
                    FrameLayout.LayoutParams.WRAP_CONTENT,
                    Gravity.BOTTOM or Gravity.CENTER_HORIZONTAL,
                ).apply { bottomMargin = dp(32) },
            )
        }
        setContentView(root)
        startBackgroundThread()

        if (checkSelfPermission(Manifest.permission.CAMERA) != PackageManager.PERMISSION_GRANTED) {
            requestPermissions(arrayOf(Manifest.permission.CAMERA), REQUEST_CAMERA)
        }
    }

    private fun dp(value: Int): Int = (value * resources.displayMetrics.density).roundToInt()

    /** Rounded translucent pill used for the overlay buttons. */
    private fun actionButton(label: String): TextView = TextView(this).apply {
        text = label
        setTextColor(Color.WHITE)
        textSize = 15f
        gravity = Gravity.CENTER
        setPadding(dp(18), dp(12), dp(18), dp(12))
        background = GradientDrawable().apply {
            setColor(0x99000000.toInt())
            cornerRadius = dp(24).toFloat()
            setStroke(dp(1), 0x66FFFFFF)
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
            Toast.makeText(this, "需要相机权限才能扫描二维码", Toast.LENGTH_SHORT).show()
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
            Toast.makeText(this, "没有可用的相机", Toast.LENGTH_SHORT).show()
            finish()
            return
        }
        this.cameraId = cameraId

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
                textureView.performHapticFeedback(HapticFeedbackConstants.VIRTUAL_KEY)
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

    /** Torch is a camera-manager toggle; it works while the preview runs. */
    private fun toggleTorch() {
        val id = cameraId
        if (id == null) {
            Toast.makeText(this, "相机尚未就绪", Toast.LENGTH_SHORT).show()
            return
        }
        val manager = getSystemService(Context.CAMERA_SERVICE) as CameraManager
        val next = !torchOn
        runCatching { manager.setTorchMode(id, next) }
            .onSuccess {
                torchOn = next
                torchButton?.text = if (next) "关闭手电筒" else "手电筒"
            }
            .onFailure {
                Toast.makeText(this, "此设备不支持手电筒", Toast.LENGTH_SHORT).show()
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
        if (torchOn) {
            val id = cameraId
            if (id != null) {
                val manager = getSystemService(Context.CAMERA_SERVICE) as CameraManager
                runCatching { manager.setTorchMode(id, false) }
            }
        }
        closeCamera()
        stopBackgroundThread()
        super.onDestroy()
    }
}

/**
 * Camera overlay: dims everything outside a centered square and draws white
 * corner brackets, so the user knows where to aim without extra dependencies.
 */
private class ViewfinderOverlay(context: Context) : View(context) {
    private val dim = Paint().apply { color = 0x99000000.toInt() }
    private val bracket = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        color = Color.WHITE
        style = Paint.Style.STROKE
        strokeWidth = dp(3)
        strokeCap = Paint.Cap.ROUND
    }
    private val frame = RectF()

    private fun dp(value: Int): Float = value * resources.displayMetrics.density

    override fun onSizeChanged(w: Int, h: Int, oldw: Int, oldh: Int) {
        super.onSizeChanged(w, h, oldw, oldh)
        val size = min(w, h) * 0.68f
        val left = (w - size) / 2f
        val top = (h - size) / 2f
        frame.set(left, top, left + size, top + size)
    }

    override fun onDraw(canvas: Canvas) {
        super.onDraw(canvas)
        if (frame.isEmpty) return
        val w = width.toFloat()
        val h = height.toFloat()

        // Dim the four bands around the square; the inside stays clear.
        canvas.drawRect(0f, 0f, w, frame.top, dim)
        canvas.drawRect(0f, frame.bottom, w, h, dim)
        canvas.drawRect(0f, frame.top, frame.left, frame.bottom, dim)
        canvas.drawRect(frame.right, frame.top, w, frame.bottom, dim)

        val len = dp(26)
        val corners = listOf(
            // left, top, dx, dy for each corner
            Triple(frame.left, frame.top, 1f to 1f),
            Triple(frame.right, frame.top, -1f to 1f),
            Triple(frame.left, frame.bottom, 1f to -1f),
            Triple(frame.right, frame.bottom, -1f to -1f),
        )
        for ((x, y, dir) in corners) {
            val (dx, dy) = dir
            canvas.drawLine(x, y, x + dx * len, y, bracket)
            canvas.drawLine(x, y, x, y + dy * len, bracket)
        }
    }
}
