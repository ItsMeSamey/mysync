import java.io.ByteArrayOutputStream
import java.io.File
import java.nio.file.Files
import java.nio.file.LinkOption
import java.nio.file.Path
import java.security.MessageDigest
import java.util.HexFormat
import javax.inject.Inject
import org.gradle.api.provider.Property
import org.gradle.api.provider.ValueSource
import org.gradle.api.provider.ValueSourceParameters
import org.gradle.process.ExecOperations

pluginManagement {
    repositories {
        google()
        mavenCentral()
        gradlePluginPortal()
    }
}

dependencyResolutionManagement {
    repositoriesMode.set(RepositoriesMode.FAIL_ON_PROJECT_REPOS)
    repositories {
        google()
        mavenCentral()
    }
}

rootProject.name = "CenteralSync"
include(":app", ":native-ui")

// The standalone app consumes the same shared project as Main. Main pins the
// embedded feature separately; there is no pin from the feature back to Main.
abstract class SharedAndroidUiCheckout : ValueSource<String, SharedAndroidUiCheckout.Params> {
    interface Params : ValueSourceParameters { val path: Property<String> }
    @get:Inject abstract val execOps: ExecOperations

    override fun obtain(): String {
        val root = Path.of(parameters.path.get()).toAbsolutePath().normalize()
        val noFollow = LinkOption.NOFOLLOW_LINKS
        val dot = root.resolve(".git")
        check(root.toRealPath() == root && (Files.isDirectory(dot, noFollow) || Files.isRegularFile(dot, noFollow))) {
            "Expected a physical sibling Centeral Git checkout: $root"
        }
        val out = ByteArrayOutputStream()
        execOps.exec {
            workingDir(root.toFile())
            commandLine("git", "--no-replace-objects", "rev-parse", "--show-toplevel", "HEAD^{commit}", "HEAD^{tree}")
            setEnvironment(listOf("PATH", "SystemRoot", "SYSTEMROOT").mapNotNull { key ->
                System.getenv(key)?.let { key to it }
            }.toMap() + mapOf(
                "GIT_CONFIG_GLOBAL" to if (File.separatorChar == '/') "/dev/null" else "NUL",
                "GIT_CONFIG_NOSYSTEM" to "1", "GIT_OPTIONAL_LOCKS" to "0",
                "GIT_TERMINAL_PROMPT" to "0", "GIT_NO_LAZY_FETCH" to "1", "GIT_ALLOW_PROTOCOL" to "",
            ))
            standardOutput = out
        }.assertNormalExitValue()
        val lines = out.toString("UTF-8").lineSequence().filter { it.isNotEmpty() }.toList()
        check(lines.size == 3 && Path.of(lines[0]).toRealPath() == root &&
            lines[1] == "ce82c294dc9f4a5208aff76f23c79484cd36c7c2" &&
            lines[2] == "36ca375a93bf1b442c3eee192b125467fe08570a") { "Restore the pinned Centeral Android sibling at $root" }
        // HEAD alone cannot authenticate worktree scripts which select the shared source.
        val sha = MessageDigest.getInstance("SHA-256")
        for ((path, expected) in mapOf(
            "android/native-ui/build.gradle" to "56a28266f4378febd98f411f924aefce39443a543b7aa0ab9fc9a4790a63c4b6",
            "android/native-ui-notices.gradle" to "1e63cdee88d406a82b057f24294cd4f45c7e0ab1c5e51b472ef838284c2020de",
            "android/native-ui-tree-observation.gradle" to "fa7121c2228bf09e921f3e3e23aeb62bdd55bb32c85de5512967dfb6f8aeb7ab"
        )) {
            val f = root.resolve(path)
            check(f.toRealPath() == f && Files.isRegularFile(f, noFollow) && Files.size(f) <= 16 * 1024 &&
                HexFormat.of().formatHex(sha.digest(Files.readAllBytes(f))) == expected) { "Wrong shared UI input: $path" }
        }
        return lines[1]
    }
}
val sharedMain = file("../../centeral")
providers.of(SharedAndroidUiCheckout::class.java) {
    parameters.path.set(sharedMain.path)
}.get()
project(":native-ui").projectDir = sharedMain.resolve("android/native-ui")
