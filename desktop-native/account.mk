# SPDX-License-Identifier: GPL-3.0-only
UI ?= ../../ui/qt
OUT ?= ../build/account
RCC ?= $(shell pkg-config --variable=libexecdir Qt6Core)/rcc

$(OUT)/centeral-qt: account.cpp instance.hpp $(UI)/applications/central/include/smallthingz/central/account.hpp $(UI)/applications/central/include/smallthingz/central/personal_apps.hpp $(UI)/surfaces.cpp $(UI)/controls.cpp $(UI)/properties.cpp $(OUT)/brand.cpp $(wildcard $(UI)/include/smallthingz/*.hpp)
	$(CXX) -std=c++17 -O2 -fPIC $(CXXFLAGS) -I$(UI)/include -I$(UI)/applications/central/include $(filter %.cpp,$^) $(shell pkg-config --cflags --libs Qt6Widgets Qt6Network) $(LDFLAGS) -o $@

$(OUT)/brand.cpp: centeral-brand.qrc centeral-desktop.svg
	mkdir -p $(OUT)
	$(RCC) $< -o $@
