cask "pace" do
  arch arm: "aarch64", intel: "x64"

  version "1.6.0"
  # Populated with per-arch hashes from SHA256SUMS.txt by packaging/homebrew/render-tap.py.
  sha256 :no_check

  url "https://github.com/mattpjohnston/pace/releases/download/v#{version}/pace_#{version}_#{arch}.dmg"
  name "pace"
  desc "Modern AI quota pacing monitor (tray app + CLI/TUI)"
  homepage "https://github.com/mattpjohnston/pace"

  livecheck do
    url :url
    strategy :github_latest
  end

  depends_on :macos

  app "pace.app"
  binary "#{appdir}/pace.app/Contents/MacOS/pace"

  uninstall quit: "dev.mattpjohnston.pace"

  zap trash: [
    "~/.cache/pace",
    "~/Library/Application Support/dev.mattpjohnston.pace",
    "~/Library/Caches/dev.mattpjohnston.pace",
    "~/Library/HTTPStorages/dev.mattpjohnston.pace",
    "~/Library/LaunchAgents/pace.plist",
    "~/Library/Preferences/dev.mattpjohnston.pace.plist",
    "~/Library/Saved Application State/dev.mattpjohnston.pace.savedState",
    "~/Library/WebKit/dev.mattpjohnston.pace",
  ]

  caveats <<~EOS
    macOS builds are currently unsigned. Before the first launch, clear Gatekeeper quarantine:
      xattr -cr #{appdir}/pace.app
  EOS
end
