# Maintainer: MrSlopster <306584837+MrSlopster@users.noreply.github.com>

pkgname=nuttty
pkgver=1.2.2
pkgrel=1
pkgdesc="A btm-inspired TUI dashboard for Network UPS Tools (NUT)"
arch=('x86_64' 'aarch64')
url="https://github.com/MrSlopster/nuttty"
license=('GPL-3.0-or-later')
depends=('gcc-libs')
makedepends=('cargo')
optdepends=('nut: monitor a locally connected UPS')
source=("$pkgname-$pkgver.tar.gz::$url/archive/refs/tags/v$pkgver.tar.gz")
sha512sums=('8deda0b0ca890ae4658b5103e89d3e9445ebaef48fb95375d21750e65f220b4c3ba975b79241fc39b624be7b68218567e22e4239587b885dd986672ba78ef3c8')
options=(!debug !lto)

prepare() {
  cd "$pkgname-$pkgver"
  cargo fetch --locked --target "$(rustc -vV | sed -n 's/host: //p')"
}

build() {
  cd "$pkgname-$pkgver"
  cargo build --release --locked --offline
}

check() {
  cd "$pkgname-$pkgver"
  cargo test --release --locked --offline
}

package() {
  cd "$pkgname-$pkgver"
  install -Dm755 "target/release/$pkgname" "$pkgdir/usr/bin/$pkgname"
  install -Dm644 README.md -t "$pkgdir/usr/share/doc/$pkgname"
  install -Dm644 LICENSE -t "$pkgdir/usr/share/licenses/$pkgname"
}
