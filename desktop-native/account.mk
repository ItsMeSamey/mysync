# SPDX-License-Identifier: MIT
UI ?= ../../ui/qt
OUT ?= ../build/account
RCC ?= $(shell pkg-config --variable=libexecdir Qt6Core)/rcc

$(OUT)/libmysync-ui.so: account.cpp instance.hpp $(UI)/applications/central/include/smallthingz/central/account.hpp $(UI)/surfaces.cpp $(UI)/controls.cpp $(UI)/properties.cpp $(OUT)/brand.cpp $(wildcard $(UI)/include/smallthingz/*.hpp)
	$(CXX) -std=c++17 -O3 -fPIC -shared -fvisibility=hidden -fvisibility-inlines-hidden $(CXXFLAGS) -I$(UI)/include -I$(UI)/applications/central/include $(filter %.cpp,$^) $(shell pkg-config --cflags --libs Qt6Widgets Qt6Network) $(LDFLAGS) -Wl,-soname,libmysync-ui.so -Wl,--strip-all -o $@

$(OUT)/brand.cpp: centeral-brand.qrc centeral-desktop.svg
	mkdir -p $(OUT)
	$(RCC) $< -o $@
