import java.io.FileInputStream
import java.util.Properties

plugins {
  alias(libs.plugins.android.application)
  alias(libs.plugins.compose.compiler)
  alias(libs.plugins.kotlin.serialization)
}

// Load external release signing credentials from outside the repository so
// private keys are never committed to Git. Open-source contributors building
// locally without a release keystore automatically fall back to debug signing.
val signingPropsFile = file(
  System.getenv("CAMSPEAK_SIGNING_PROPS")
    ?: "${System.getProperty("user.home")}/.camspeak-signing/signing.properties"
)
val releaseSigningProps = Properties().apply {
  if (signingPropsFile.exists()) {
    FileInputStream(signingPropsFile).use { load(it) }
  }
}
val hasReleaseSigning = releaseSigningProps.getProperty("storeFile")?.let { file(it).exists() } == true

android {
  namespace = "com.camspeak.app"
  compileSdk = 36
  defaultConfig {
    applicationId = "com.camspeak.app"
    minSdk = 26
    targetSdk = 35
    versionCode = 11
    versionName = "1.2.0"
    ndk {
      // Universal ABI coverage: modern 64-bit phones, older 32-bit ARM phones, and emulators/x86_64 tablets.
      abiFilters += listOf("arm64-v8a", "armeabi-v7a", "x86_64")
    }
  }

  signingConfigs {
    if (hasReleaseSigning) {
      create("release") {
        storeFile = file(releaseSigningProps.getProperty("storeFile"))
        storePassword = releaseSigningProps.getProperty("storePassword")
        keyAlias = releaseSigningProps.getProperty("keyAlias")
        keyPassword = releaseSigningProps.getProperty("keyPassword")
      }
    }
  }

  buildTypes {
    release {
      isMinifyEnabled = false
      signingConfig = if (hasReleaseSigning) {
        signingConfigs.getByName("release")
      } else {
        signingConfigs.getByName("debug")
      }
      proguardFiles(getDefaultProguardFile("proguard-android-optimize.txt"), "proguard-rules.pro")
    }
  }
  compileOptions {
    sourceCompatibility = JavaVersion.VERSION_17
    targetCompatibility = JavaVersion.VERSION_17
  }
  buildFeatures {
    compose = true
    aidl = false
    buildConfig = true
    shaders = false
  }

  packaging {
    resources {
      excludes += "/META-INF/{AL2.0,LGPL2.1}"
    }
  }
}

kotlin {
  jvmToolchain(17)
}

dependencies {
  val composeBom = platform(libs.androidx.compose.bom)
  implementation(composeBom)
  androidTestImplementation(composeBom)

  implementation(libs.androidx.core.ktx)
  implementation(libs.androidx.lifecycle.runtime.ktx)
  implementation(libs.androidx.activity.compose)
  implementation(libs.androidx.lifecycle.runtime.compose)
  implementation(libs.androidx.lifecycle.viewmodel.compose)

  implementation(libs.androidx.compose.ui)
  implementation(libs.androidx.compose.ui.tooling.preview)
  implementation(libs.androidx.compose.material3)
  debugImplementation(libs.androidx.compose.ui.tooling)

  // Lightweight pure-Java ZXing core for offline QR pairing without Google Play Services.
  implementation("com.google.zxing:core:3.5.3")

  testImplementation(libs.junit)
}
