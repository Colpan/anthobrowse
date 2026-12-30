class Anthobrowse < Formula
  desc "Zero-FPS headless browser engine with action probe and pluggable decision driver"
  homepage "https://github.com/Colpan/anthobrowse"
  url "https://github.com/Colpan/anthobrowse/archive/refs/tags/v0.3.4.tar.gz"
  sha256 "bfdde60ab1da8232e550bd6313c50479dfbd069918a7d2f5d2686805e95e3797"
  license "MIT"
  head "https://github.com/Colpan/anthobrowse.git", branch: "main"

  depends_on "rust" => :build

  on_linux do
    depends_on "pkgconf" => :build
    depends_on "openssl@3"
  end

  def install
    system "cargo", "install", *std_cargo_args, "--features", "decision"
  end

  def caveats
    <<~EOS
      To download and configure `chrome-headless-shell` into your user cache directory, run once:
        anthobrowse setup
    EOS
  end

  test do
    assert_match "anthobrowse", shell_output("#{bin}/anthobrowse --version")
  end
end
