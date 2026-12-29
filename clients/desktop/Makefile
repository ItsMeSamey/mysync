# SPDX-License-Identifier: MIT
CC ?= cc
CARGO ?= cargo
STRIP ?= strip
PREFIX ?= /usr
LIBDIR ?= $(PREFIX)/lib
CFLAGS ?= -O2
WARN = -std=c11 -Wall -Wextra -Werror
ROOT := $(abspath ../..)
CARGO_TARGET_DIR ?= $(ROOT)/target
CARGO_MODE ?= release
CARGO_BUILD_FLAGS ?= --locked
# Enable only for packages targeting glibc >= 2.36.
PACK_RELR ?= 0
RELR_FLAGS = $(if $(filter 1,$(PACK_RELR)),-Wl$(comma)-z$(comma)pack-relative-relocs,)
comma := ,
CARGO_MODE_FLAG = $(if $(filter release,$(CARGO_MODE)),--release,)
# The shared Rust SDK supplies framing and validation. The static archive is
# a private build input; consumers link only the versioned shared library.
RUST_ARCHIVE := $(abspath $(CARGO_TARGET_DIR))/$(CARGO_MODE)/libmysync.a
RUST_SYSTEM_LIBS = -lgcc_s -lutil -lrt -lpthread -lm -ldl -lc
all: libmysync.so smoke
$(RUST_ARCHIVE): FORCE
	CARGO_TARGET_DIR="$(abspath $(CARGO_TARGET_DIR))" CARGO_PROFILE_RELEASE_STRIP=none $(CARGO) build --manifest-path "$(ROOT)/Cargo.toml" $(CARGO_BUILD_FLAGS) $(CARGO_MODE_FLAG) -p mysync-client --lib
libmysync.so.1.0.0: $(RUST_ARCHIVE) exports.map
	$(CC) -shared $(RELR_FLAGS) -Wl,-soname,libmysync.so.1 -Wl,--version-script,exports.map -Wl,-z,defs -Wl,--gc-sections -o $@ -Wl,--whole-archive "$(RUST_ARCHIVE)" -Wl,--no-whole-archive $(RUST_SYSTEM_LIBS)
	$(STRIP) --strip-unneeded $@
libmysync.so.1: libmysync.so.1.0.0
	ln -sfn $< $@
libmysync.so: libmysync.so.1
	ln -sfn $< $@
smoke: smoke.c mysync.h libmysync.so
	$(CC) $(CPPFLAGS) $(CFLAGS) $(WARN) -o $@ smoke.c -L. -lmysync
test: all
	LD_LIBRARY_PATH="$(CURDIR)" ./smoke
	python3 test_client.py
	readelf -d smoke | grep -F '[libmysync.so.1]'
	readelf -d libmysync.so.1.0.0 | grep -F '[libmysync.so.1]'
	readelf --version-info libmysync.so.1.0.0 | grep -F 'MYSYNC_1'
install: libmysync.so
	if [ "$(MY_LOCAL_PACKAGE)" = 1 ] && [ -n "$(MY_LOCAL_NOTICE_DIR)" ] && [ -z "$(DESTDIR)" ]; then echo "External notices require an explicit package DESTDIR" >&2; exit 1; fi
	install -Dm644 libmysync.so.1.0.0 "$(DESTDIR)$(LIBDIR)/libmysync.so.1.0.0"
	ln -sfn libmysync.so.1.0.0 "$(DESTDIR)$(LIBDIR)/libmysync.so.1"
	ln -sfn libmysync.so.1 "$(DESTDIR)$(LIBDIR)/libmysync.so"
	install -Dm644 mysync.h "$(DESTDIR)$(PREFIX)/include/mysync.h"
	install -d "$(DESTDIR)$(LIBDIR)/pkgconfig"
	sed -e 's|@PREFIX@|$(PREFIX)|g' -e 's|@LIBDIR@|$(LIBDIR)|g' mysync.pc.in > "$(DESTDIR)$(LIBDIR)/pkgconfig/mysync.pc"
	if [ "$(MY_LOCAL_PACKAGE)" != 1 ]; then install -Dm644 LICENSE "$(DESTDIR)$(PREFIX)/share/licenses/libmysync/LICENSE"; fi
	MY_LOCAL_PACKAGE="$(MY_LOCAL_PACKAGE)" MY_LOCAL_NOTICE_DIR="$(MY_LOCAL_NOTICE_DIR)" MY_LOCAL_STAGE_ROOT="$(DESTDIR)" CARGO="$(CARGO)" python3 package-notices.py "$(DESTDIR)$(PREFIX)/share/licenses/libmysync"
FORCE:
.PHONY: all test install FORCE
