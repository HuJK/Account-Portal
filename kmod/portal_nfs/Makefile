KVER ?= $(shell uname -r)
KDIR ?= /lib/modules/$(KVER)/build

# Build with the compiler the kernel was built with: Ubuntu's HWE kernels use a newer gcc
# than the release's default, and DKMS calls plain `make`. An explicit CC= wins.
ifeq ($(origin CC),default)
KERNEL_CC := $(shell sed -n 's/^CONFIG_CC_VERSION_TEXT="\([^ ]*\) .*/\1/p' $(KDIR)/.config 2>/dev/null)
ifneq ($(and $(KERNEL_CC),$(shell command -v $(KERNEL_CC) 2>/dev/null)),)
KBUILD_CC := CC=$(KERNEL_CC)
endif
else
KBUILD_CC := CC=$(CC)
endif

all:
	$(MAKE) -C $(KDIR) M=$(CURDIR) $(KBUILD_CC) modules

clean:
	$(MAKE) -C $(KDIR) M=$(CURDIR) clean

.PHONY: all clean
