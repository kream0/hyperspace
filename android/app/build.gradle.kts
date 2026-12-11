import java.io.File
import java.io.FileInputStream
import java.util.Properties

plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

// Release signing. The key lives outside this repository. The environment variable
// HYPERSPACE_KEYSTORE_PROPERTIES names a properties file with the keys storeFile,
// storePassword, keyAlias and keyPassword (storeFile may be relative to that file's
// folder). When the variable is unset, or the file or one of its keys is missing,
// the release build is unsigned.
class ReleaseKey(val storeFile: File, val storePassword: String, val keyAlias: String, val keyPassword: String)

val releaseKey: ReleaseKey? = run {
    val name = System.getenv("HYPERSPACE_KEYSTORE_PROPERTIES")?.trim().orEmpty()
    if (name.isEmpty()) return@run null
    val propsFile = File(name)
    if (!propsFile.isFile) {
        logger.warn("hyperspace: HYPERSPACE_KEYSTORE_PROPERTIES does not name a readable file; the release build is unsigned.")
        return@run null
    }
    val props = Properties()
    FileInputStream(propsFile).use { props.load(it) }
    val wanted = listOf("storeFile", "storePassword", "keyAlias", "keyPassword")
    val missing = wanted.filter { props.getProperty(it).isNullOrBlank() }
    if (missing.isNotEmpty()) {
        logger.warn("hyperspace: the keystore properties file lacks ${missing.joinToString()}; the release build is unsigned.")
        return@run null
    }
    var store = File(props.getProperty("storeFile").trim())
    if (!store.isAbsolute) store = File(propsFile.absoluteFile.parentFile, store.path)
    if (!store.isFile) {
        logger.warn("hyperspace: the keystore named in the properties file does not exist; the release build is unsigned.")
        return@run null
    }
    ReleaseKey(store, props.getProperty("storePassword"), props.getProperty("keyAlias").trim(), props.getProperty("keyPassword"))
}

android {
    namespace = "io.github.kream0.hyperspace"
    compileSdk = 35

    defaultConfig {
        applicationId = "io.github.kream0.hyperspace"
        minSdk = 29
        targetSdk = 35
        versionCode = 1
        versionName = "0.6.0-beta1"
        ndk {
            abiFilters += "arm64-v8a"
        }
    }

    signingConfigs {
        if (releaseKey != null) {
            create("release") {
                storeFile = releaseKey.storeFile
                storePassword = releaseKey.storePassword
                keyAlias = releaseKey.keyAlias
                keyPassword = releaseKey.keyPassword
            }
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = false
            isShrinkResources = false
            signingConfig = if (releaseKey != null) signingConfigs.getByName("release") else null
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    kotlinOptions {
        jvmTarget = "17"
    }

    buildFeatures {
        buildConfig = true
    }

    packaging {
        jniLibs {
            // Stored uncompressed and page aligned in the apk (the AGP default).
            useLegacyPackaging = false
        }
    }

    lint {
        abortOnError = true
        checkReleaseBuilds = true
    }
}

dependencies {
    testImplementation("junit:junit:4.13.2")
}
