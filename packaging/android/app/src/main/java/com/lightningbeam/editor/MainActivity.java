package com.lightningbeam.editor;

import com.google.androidgamesdk.GameActivity;

/** Everything is in the native library, which starts at android_main in main.rs */
public class MainActivity extends GameActivity {
    static {
        System.loadLibrary("lightningbeam");
    }
}
