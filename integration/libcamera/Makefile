CXX ?= c++
PKGCONF ?= pkg-config
TARGET := libomafaze_libcamera.so

.PHONY: all clean
all: $(TARGET)

$(TARGET): libcamera-addon.cpp
	$(CXX) -std=c++17 -O2 -Wall -Wextra -fPIC -shared \
		$(shell $(PKGCONF) --cflags libcamera) \
		-o $@ $< \
		$(shell $(PKGCONF) --libs libcamera)

clean:
	rm -f $(TARGET)
