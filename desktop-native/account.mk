# SPDX-License-Identifier: GPL-3.0-only
UI ?= ../../ui/qt
OUT ?= ../build/account
RCC ?= $(shell pkg-config --variable=libexecdir Qt6Core)/rcc

$(OUT)/centeral-qt: account.cpp $(UI)/surfaces.cpp $(UI)/controls.cpp $(UI)/properties.cpp $(OUT)/brand.cpp $(wildcard $(UI)/include/smallthingz/*.hpp)
	$(CXX) -std=c++17 -O2 -fPIC $(CXXFLAGS) -I$(UI)/include $(filter %.cpp,$^) $(shell pkg-config --cflags --libs Qt6Widgets) $(LDFLAGS) -o $@

$(OUT)/brand.cpp: centeral-brand.qrc centeral-desktop.svg
	mkdir -p $(OUT)
	$(RCC) $< -o $@
