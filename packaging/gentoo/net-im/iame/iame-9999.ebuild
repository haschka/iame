# Copyright 2026 Gentoo Authors
# Distributed under the terms of the GNU General Public License v2

EAPI=8

RUST_MIN_VER="1.96.0"

inherit cargo git-r3

DESCRIPTION="Friendly terminal Matrix client with Emacs keys, mouse, E2EE, images, voice messages and calls"
# TODO: adjust to the real repository
HOMEPAGE="https://github.com/haschka/iame"
EGIT_REPO_URI="https://github.com/haschka/iame.git"

LICENSE="|| ( Apache-2.0 MIT )"
# Dependent crate licenses are not tracked for the live ebuild
SLOT="0"

IUSE="+calls +voice"

DEPEND="
	dev-db/sqlite:3
	calls? (
		media-libs/gstreamer:1.0
		media-libs/gst-plugins-base:1.0
		media-libs/gst-plugins-bad:1.0
	)
	voice? (
		media-libs/gstreamer:1.0
		media-libs/gst-plugins-base:1.0
	)
"
RDEPEND="
	${DEPEND}
	calls? (
		media-libs/gst-plugins-base:1.0[alsa,opengl]
		media-libs/gst-plugins-good:1.0
		media-plugins/gst-plugins-dtls:1.0
		media-plugins/gst-plugins-libnice
		media-plugins/gst-plugins-opus:1.0
		media-plugins/gst-plugins-srtp:1.0
		media-plugins/gst-plugins-v4l2:1.0
		media-plugins/gst-plugins-vpx:1.0
		media-plugins/gst-plugins-webrtc:1.0
	)
	voice? (
		media-libs/gst-plugins-base:1.0[alsa,ogg]
		media-libs/gst-plugins-good:1.0
		media-plugins/gst-plugins-opus:1.0
	)
"
BDEPEND="virtual/pkgconfig"

QA_FLAGS_IGNORED="usr/bin/iame"

DOCS=( README.md )

src_configure() {
	local myfeatures=(
		$(usev calls)
		$(usev voice)
	)
	cargo_src_configure --no-default-features
}

src_install() {
	cargo_src_install
	doman doc/iame.1
	einstalldocs
	docinto examples
	newdoc doc/config.toml config.toml.example
}

pkg_postinst() {
	elog "Run 'iame' to log in. Press F1 for key bindings, see also iame(1)."
	elog "For xterm, set 'XTerm*metaSendsEscape: true' (Meta key) and"
	elog "'XTerm*decTerminalID: vt340' for sixel images (x11-terms/xterm[sixel])."
	elog "Optional runtime helpers: media-gfx/feh, media-video/mpv,"
	elog "x11-misc/xdg-utils, x11-libs/libnotify (notify-send), x11-misc/xclip."
}

src_unpack() {
	git-r3_src_unpack
	# cargo fetch/vendor work on the Cargo.toml of the current directory
	pushd "${S}" >/dev/null || die
	cargo_live_src_unpack
	popd >/dev/null || die
}
