# SPDX-License-Identifier: MIT
CC ?= cc
PREFIX ?= /usr
LIBDIR ?= $(PREFIX)/lib
CFLAGS ?= -O2
CPPFLAGS += $(shell pkg-config --cflags libcrypto json-c)
LIBS = $(shell pkg-config --libs libcrypto json-c) -pthread
WARN = -std=c11 -Wall -Wextra -Werror
all: libmysync.so smoke
libmysync.so.1.0.0: mysync.c mysync.h exports.map
	$(CC) $(CPPFLAGS) $(CFLAGS) $(WARN) -fPIC -shared -Wl,-soname,libmysync.so.1 -Wl,--version-script,exports.map -Wl,-z,defs -o $@ mysync.c $(LIBS)
libmysync.so.1: libmysync.so.1.0.0
	ln -sfn $< $@
libmysync.so: libmysync.so.1
	ln -sfn $< $@
smoke: smoke.c libmysync.so
	$(CC) $(CPPFLAGS) $(CFLAGS) $(WARN) -o $@ smoke.c -L. -lmysync
test: all
	LD_LIBRARY_PATH="$(CURDIR)" ./smoke
	python3 test_client.py
	readelf -d smoke | grep -F '[libmysync.so.1]'
	readelf -d libmysync.so.1.0.0 | grep -F '[libmysync.so.1]'
install: libmysync.so
	install -Dm755 libmysync.so.1.0.0 "$(DESTDIR)$(LIBDIR)/libmysync.so.1.0.0"
	ln -sfn libmysync.so.1.0.0 "$(DESTDIR)$(LIBDIR)/libmysync.so.1"
	ln -sfn libmysync.so.1 "$(DESTDIR)$(LIBDIR)/libmysync.so"
	install -Dm644 mysync.h "$(DESTDIR)$(PREFIX)/include/mysync.h"
	install -d "$(DESTDIR)$(LIBDIR)/pkgconfig"
	sed -e 's|@PREFIX@|$(PREFIX)|g' -e 's|@LIBDIR@|$(LIBDIR)|g' mysync.pc.in > "$(DESTDIR)$(LIBDIR)/pkgconfig/mysync.pc"
	install -Dm644 LICENSE "$(DESTDIR)$(PREFIX)/share/licenses/libmysync/LICENSE"
.PHONY: all test install
