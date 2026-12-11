class Pace < Formula
  desc "Lightweight AI quota pacing monitor CLI and TUI"
  homepage "https://github.com/mattpjohnston/pace"
  version "1.1.0"
  license "MIT"

  # Populated with release archive SHA-256 hashes by packaging/homebrew/render-tap.py.
  on_macos do
    on_arm do
      url "https://github.com/mattpjohnston/pace/releases/download/v#{version}/pace-v#{version}-aarch64-apple-darwin.tar.gz"
    end

    on_intel do
      url "https://github.com/mattpjohnston/pace/releases/download/v#{version}/pace-v#{version}-x86_64-apple-darwin.tar.gz"
    end
  end

  on_linux do
    depends_on arch: :x86_64

    on_intel do
      url "https://github.com/mattpjohnston/pace/releases/download/v#{version}/pace-v#{version}-x86_64-unknown-linux-gnu.tar.gz"
    end
  end

  def install
    bin.install "pace"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/pace --version")
  end
end
