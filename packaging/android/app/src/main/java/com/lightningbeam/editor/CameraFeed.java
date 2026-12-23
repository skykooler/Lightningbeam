package com.lightningbeam.editor;

import android.app.Activity;
import android.content.Context;
import android.graphics.ImageFormat;
import android.hardware.camera2.CameraAccessException;
import android.hardware.camera2.CameraCaptureSession;
import android.hardware.camera2.CameraCharacteristics;
import android.hardware.camera2.CameraDevice;
import android.hardware.camera2.CameraManager;
import android.hardware.camera2.CaptureRequest;
import android.media.Image;
import android.media.ImageReader;
import android.os.Handler;
import android.os.HandlerThread;
import android.util.Size;
import android.view.Surface;
import java.nio.ByteBuffer;
import java.util.Collections;

/** Sends a camera's pictures to webcam/android.rs in lightningbeam-core */
final class CameraFeed {
    /** `upright` is how far to turn the picture clockwise, in degrees. The buffers are only valid during this. */
    private static native void frame(ByteBuffer y, ByteBuffer u, ByteBuffer v, int yStride, int uvStride, int uvStep,
                                     int width, int height, int upright, long time);
    private static native void failed(String error);

    private final Activity activity;
    private final CameraManager manager;
    /** Pictures have their own thread, as they'd hold up stopping if they arrive faster than we can use them */
    private final Handler pictures;
    // Everything below is only used on this thread, but `send` reads some of it, so changing that needs the lock
    private final Handler handler;
    /** The camera to use while the app is on the screen, or null */
    private String wanted;
    private boolean onScreen = true;
    private int sensorTurn;
    private boolean front;
    /** Goes up whenever a camera is closed, so that what one reports after that can be ignored */
    private int current;
    private CameraDevice camera;
    private ImageReader reader;

    CameraFeed(Activity activity) {
        this.activity = activity;
        manager = (CameraManager) activity.getSystemService(Context.CAMERA_SERVICE);
        handler = thread("camera");
        pictures = thread("camera pictures");
    }

    private static Handler thread(String name) {
        HandlerThread thread = new HandlerThread(name);
        thread.start();
        return new Handler(thread.getLooper());
    }

    /** The main camera on each side and any that are plugged in, front first, as lines of ID, tab and name */
    String list() throws CameraAccessException {
        String front = "", back = "", others = "";
        for (String id : manager.getCameraIdList()) {
            CameraCharacteristics about = manager.getCameraCharacteristics(id);
            Integer facing = about.get(CameraCharacteristics.LENS_FACING);
            if (about.get(CameraCharacteristics.SCALER_STREAM_CONFIGURATION_MAP) == null || facing == null) {
                continue;
            }
            // Android lists the main one on each side first
            if (facing == CameraCharacteristics.LENS_FACING_FRONT) {
                front = front.isEmpty() ? id + "\tFront camera\n" : front;
            } else if (facing == CameraCharacteristics.LENS_FACING_BACK) {
                back = back.isEmpty() ? id + "\tBack camera\n" : back;
            } else {
                others += id + "\tCamera " + id + "\n";
            }
        }
        return front + back + others;
    }

    void open(String id) {
        handler.post(() -> {
            wanted = id;
            start();
        });
    }

    void close() {
        handler.post(() -> {
            wanted = null;
            stop();
        });
    }

    /** Android takes cameras away from apps that aren't on the screen */
    void setOnScreen(boolean shown) {
        handler.post(() -> {
            onScreen = shown;
            if (shown) {
                start();
            } else {
                stop();
            }
        });
    }

    private void stop() {
        current++;
        if (camera != null) {
            camera.close();
            camera = null;
        }
        synchronized (this) {
            if (reader != null) {
                reader.close();
                reader = null;
            }
        }
    }

    private void fail(String error) {
        stop();
        wanted = null;
        failed(error);
    }

    private void start() {
        stop();
        if (wanted == null || !onScreen) {
            return;
        }
        int mine = current;
        try {
            CameraCharacteristics about = manager.getCameraCharacteristics(wanted);
            Integer turn = about.get(CameraCharacteristics.SENSOR_ORIENTATION);
            Integer facing = about.get(CameraCharacteristics.LENS_FACING);
            Size size = null;
            for (Size s : about.get(CameraCharacteristics.SCALER_STREAM_CONFIGURATION_MAP)
                    .getOutputSizes(ImageFormat.YUV_420_888)) {
                if (size == null || distance(s) < distance(size)) {
                    size = s;
                }
            }
            synchronized (this) {
                sensorTurn = turn == null ? 0 : turn;
                front = facing != null && facing == CameraCharacteristics.LENS_FACING_FRONT;
                reader = ImageReader.newInstance(size.getWidth(), size.getHeight(), ImageFormat.YUV_420_888, 3);
                reader.setOnImageAvailableListener(this::send, pictures);
            }
            Surface surface = reader.getSurface();
            manager.openCamera(wanted, new CameraDevice.StateCallback() {
                @Override
                public void onOpened(CameraDevice opened) {
                    if (mine != current) {
                        opened.close();
                        return;
                    }
                    camera = opened;
                    try {
                        run(opened, surface, mine);
                    } catch (CameraAccessException | IllegalStateException e) {
                        fail("It stopped while it was starting.");
                    }
                }

                @Override
                public void onDisconnected(CameraDevice lost) {
                    lost.close();
                    if (mine == current) {
                        fail("Another app is using it.");
                    }
                }

                @Override
                public void onError(CameraDevice broken, int error) {
                    broken.close();
                    if (mine == current) {
                        fail(error == ERROR_CAMERA_IN_USE || error == ERROR_MAX_CAMERAS_IN_USE
                            ? "Another app is using it." : "It stopped working (error " + error + ").");
                    }
                }
            }, handler);
        } catch (CameraAccessException | SecurityException | IllegalArgumentException | NullPointerException e) {
            fail(e.getMessage() == null ? "It isn't available." : e.getMessage());
        }
    }

    /** How far a size is from the one we want */
    private static int distance(Size size) {
        return Math.abs(size.getWidth() - 1280) + Math.abs(size.getHeight() - 720);
    }

    @SuppressWarnings("deprecation") // its replacement says the same in more words
    private void run(CameraDevice opened, Surface surface, int mine) throws CameraAccessException {
        opened.createCaptureSession(Collections.singletonList(surface), new CameraCaptureSession.StateCallback() {
            @Override
            public void onConfigured(CameraCaptureSession session) {
                if (mine != current) {
                    return;
                }
                try {
                    CaptureRequest.Builder request = opened.createCaptureRequest(CameraDevice.TEMPLATE_RECORD);
                    request.addTarget(surface);
                    session.setRepeatingRequest(request.build(), null, handler);
                } catch (CameraAccessException | IllegalStateException e) {
                    fail("It stopped while it was starting.");
                }
            }

            @Override
            public void onConfigureFailed(CameraCaptureSession session) {
                if (mine == current) {
                    fail("It can't send pictures to the app.");
                }
            }
        }, handler);
    }

    private synchronized void send(ImageReader from) {
        if (from != reader) {
            return;
        }
        try (Image image = from.acquireLatestImage()) {
            if (image == null) {
                return;
            }
            Image.Plane[] planes = image.getPlanes();
            frame(planes[0].getBuffer(), planes[1].getBuffer(), planes[2].getBuffer(), planes[0].getRowStride(),
                planes[1].getRowStride(), planes[1].getPixelStride(), image.getWidth(), image.getHeight(), upright(),
                image.getTimestamp());
        }
    }

    @SuppressWarnings("deprecation") // its replacement needs Android 11
    private int upright() {
        int screen;
        switch (activity.getWindowManager().getDefaultDisplay().getRotation()) {
            case Surface.ROTATION_90: screen = 90; break;
            case Surface.ROTATION_180: screen = 180; break;
            case Surface.ROTATION_270: screen = 270; break;
            default: screen = 0;
        }
        return (sensorTurn + (front ? screen : 360 - screen)) % 360;
    }
}
