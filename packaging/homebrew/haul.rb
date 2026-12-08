# Homebrew cask template; packaging/fill-release.sh fills the placeholders from a release.
# TODO(release): submit to Homebrew/homebrew-cask (or a tap) after the first signed release.
cask "haul" do
  arch arm: "arm64", intel: "x64"

  version "{{VERSION}}"
  sha256 arm:   "{{SHA256_OSX_ARM64_ZIP}}",
         intel: "{{SHA256_OSX_X64_ZIP}}"

  url "{{RELEASE_URL}}/Haul-#{version}-osx-#{arch}.zip"
  name "Haul"
  desc "Fast multi-connection download manager with torrents"
  homepage "{{HOMEPAGE}}"

  livecheck do
    url :url
    strategy :github_latest
  end

  # Haul updates itself (velopack) when installed this way.
  auto_updates true
  depends_on macos: ">= :big_sur"

  app "Haul.app"
  binary "#{appdir}/Haul.app/Contents/MacOS/haul"

  uninstall quit:      "com.amazynk.Haul",
            launchctl: "com.amazynk.Haul",
            delete:    "~/Library/LaunchAgents/com.amazynk.Haul.plist"

  zap trash: [
    "~/Library/Application Support/Haul",
    "~/Library/Caches/Haul",
    "~/Library/Preferences/Haul",
    "~/Library/Application Support/Google/Chrome/NativeMessagingHosts/com.amazynk.haul.json",
    "~/Library/Application Support/Mozilla/NativeMessagingHosts/com.amazynk.haul.json",
  ]
end
