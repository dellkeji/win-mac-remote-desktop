// 通过私有类 CGVirtualDisplay 创建虚拟显示器。
//
// 为什么用 objc_msgSend 而不是直接调用：这些类不在公开 SDK 里，编译期没有符号，
// 直接用会链接失败。运行时按类名查找，再用 objc_msgSend 发消息即可；
// BetterDisplay、DeskPad、Chromium 都是这么做的。
//
// macOS 26 上的实际接口（用 class_copyPropertyList 导出来的）：
//   CGVirtualDisplayDescriptor: name, maxPixelsWide, maxPixelsHigh, sizeInMillimeters,
//                               serialNum, vendorID, productID, red/green/bluePrimary,
//                               whitePoint, queue, terminationHandler
//   CGVirtualDisplaySettings:   modes, hiDPI, rotation, isReference, refreshDeadline
//   CGVirtualDisplayMode:       initWithWidth:height:refreshRate:
//
// 已知行为：
// - 创建后不要再用 CGDisplaySetDisplayMode 改模式，否则句柄释放后显示器删不掉
// - 每块新显示器会在 /Library/ColorSync/Profiles/Displays 留一个 ICC 文件，名字要稳定

#include <unistd.h>
#include <IOKit/IOKitLib.h>
#include <IOKit/pwr_mgt/IOPMLib.h>
#include <IOKit/hidsystem/event_status_driver.h>
#include <IOKit/hidsystem/ev_keymap.h>
#include <IOKit/hidsystem/IOHIDLib.h>
#include <IOKit/hidsystem/IOHIDParameter.h>
#import "VirtualDisplay.h"

#import <CoreGraphics/CoreGraphics.h>
#import <Foundation/Foundation.h>
#import <objc/message.h>

static id gDisplay = nil;
static char gLastError[256] = {0};

const char *VDLastError(void) {
    return gLastError;
}

static Class classNamed(NSString *name) {
    Class cls = NSClassFromString(name);
    if (!cls) {
        snprintf(gLastError, sizeof(gLastError), "找不到私有类 %s", name.UTF8String);
    }
    return cls;
}

uint32_t VDCreateDisplay(const char *name, int width, int height, bool hiDPI, int refreshRate) {
    gLastError[0] = '\0';
    if (gDisplay) {
        return [[gDisplay valueForKey:@"displayID"] unsignedIntValue];
    }
    if (!name || width <= 0 || height <= 0 || refreshRate <= 0) {
        snprintf(gLastError, sizeof(gLastError), "虚拟显示器参数无效");
        return 0;
    }

    Class descriptorClass = classNamed(@"CGVirtualDisplayDescriptor");
    Class displayClass = classNamed(@"CGVirtualDisplay");
    Class settingsClass = classNamed(@"CGVirtualDisplaySettings");
    Class modeClass = classNamed(@"CGVirtualDisplayMode");
    if (!descriptorClass || !displayClass || !settingsClass || !modeClass) {
        return 0;
    }

    @try {
        id descriptor = ((id (*)(id, SEL))objc_msgSend)((id)descriptorClass, sel_registerName("new"));
        id settings = ((id (*)(id, SEL))objc_msgSend)((id)settingsClass, sel_registerName("new"));

        [descriptor setValue:[NSString stringWithUTF8String:name] forKey:@"name"];
        [descriptor setValue:@(width) forKey:@"maxPixelsWide"];
        [descriptor setValue:@(height) forKey:@"maxPixelsHigh"];
        [descriptor setValue:[NSValue valueWithSize:CGSizeMake(width / 2.0, height / 2.0)]
                      forKey:@"sizeInMillimeters"];
        // 固定硬件身份，重启时复用显示器配置，避免每次生成新的 ICC 文件。
        // 名称区分 agent 与探针，尺寸变化则使用不同序列号。
        uint32_t serial = 2166136261u;
        for (const unsigned char *p = (const unsigned char *)name; *p; ++p) {
            serial = (serial ^ *p) * 16777619u;
        }
        serial = (serial ^ (uint32_t)width) * 16777619u;
        serial = (serial ^ (uint32_t)height) * 16777619u;
        [descriptor setValue:@(serial) forKey:@"serialNum"];
        [descriptor setValue:@(0x574D52u) forKey:@"productID"];
        [descriptor setValue:@(0x1234u) forKey:@"vendorID"];
        [descriptor setValue:[NSValue valueWithPoint:CGPointMake(0.64, 0.33)] forKey:@"redPrimary"];
        [descriptor setValue:[NSValue valueWithPoint:CGPointMake(0.30, 0.60)] forKey:@"greenPrimary"];
        [descriptor setValue:[NSValue valueWithPoint:CGPointMake(0.15, 0.06)] forKey:@"bluePrimary"];
        [descriptor setValue:[NSValue valueWithPoint:CGPointMake(0.3127, 0.3290)] forKey:@"whitePoint"];
        ((void (*)(id, SEL, id))objc_msgSend)(
            descriptor, sel_registerName("setQueue:"), dispatch_get_main_queue());

        id display = ((id (*)(id, SEL, id))objc_msgSend)(
            ((id (*)(id, SEL))objc_msgSend)((id)displayClass, sel_registerName("alloc")),
            sel_registerName("initWithDescriptor:"),
            descriptor);
        if (!display) {
            snprintf(gLastError, sizeof(gLastError), "initWithDescriptor 返回空");
            return 0;
        }

        id mode = ((id (*)(id, SEL, NSUInteger, NSUInteger, CGFloat))objc_msgSend)(
            ((id (*)(id, SEL))objc_msgSend)((id)modeClass, sel_registerName("alloc")),
            sel_registerName("initWithWidth:height:refreshRate:"),
            (NSUInteger)width,
            (NSUInteger)height,
            (CGFloat)refreshRate);

        [settings setValue:(hiDPI ? @(2) : @(0)) forKey:@"hiDPI"];
        [settings setValue:@[mode] forKey:@"modes"];

        BOOL applied = ((BOOL (*)(id, SEL, id))objc_msgSend)(
            display, sel_registerName("applySettings:"), settings);
        if (!applied) {
            snprintf(gLastError, sizeof(gLastError), "applySettings 返回 NO");
            return 0;
        }

        NSNumber *identifier = [display valueForKey:@"displayID"];
        if (!identifier || identifier.unsignedIntValue == 0) {
            snprintf(gLastError, sizeof(gLastError), "读不到 displayID");
            return 0;
        }
        gDisplay = display;
        return identifier.unsignedIntValue;
    } @catch (NSException *exception) {
        snprintf(
            gLastError, sizeof(gLastError), "%s: %s",
            exception.name.UTF8String ?: "异常",
            exception.reason.UTF8String ?: "");
        return 0;
    }
}

void VDDestroyDisplay(void) {
    gDisplay = nil;  // ARC 下最后一个强引用消失即释放
}


bool VDPostCapsLock(void) {
    // 打开 IOHIDSystem 的参数连接，再用 IOHIDPostEvent 投递“系统定义”的 Caps Lock 键事件。
    // 只投递成功还不够：调用方需要自己读回 CapsLock 状态确认。
    io_service_t service = IOServiceGetMatchingService(
        kIOMainPortDefault, IOServiceMatching(kIOHIDSystemClass));
    if (!service) {
        return false;
    }
    io_connect_t connect = 0;
    kern_return_t kr = IOServiceOpen(
        service, mach_task_self(), kIOHIDParamConnectType, &connect);
    IOObjectRelease(service);
    if (kr != KERN_SUCCESS) {
        return false;
    }
    NXEventData event = {0};
    IOGPoint location = {0, 0};
    event.compound.subType = NX_SUBTYPE_AUX_CONTROL_BUTTONS;
    event.compound.misc.L[0] = (NX_KEYTYPE_CAPS_LOCK << 16) | (NX_KEYDOWN << 8);
    kr = IOHIDPostEvent(connect, NX_SYSDEFINED, location, &event, kNXEventDataVersion, 0, FALSE);
    usleep(30 * 1000);
    event.compound.misc.L[0] = (NX_KEYTYPE_CAPS_LOCK << 16) | (NX_KEYUP << 8);
    kern_return_t kr2 =
        IOHIDPostEvent(connect, NX_SYSDEFINED, location, &event, kNXEventDataVersion, 0, FALSE);
    usleep(30 * 1000);
    IOServiceClose(connect);
    return kr == KERN_SUCCESS && kr2 == KERN_SUCCESS;
}


static IOPMAssertionID gDisplayAssertion = 0;

bool VDDisplayKeepAwake(bool enable) {
    if (!enable) {
        if (gDisplayAssertion != 0) {
            IOPMAssertionRelease(gDisplayAssertion);
            gDisplayAssertion = 0;
        }
        return true;
    }
    // 先宣告一次用户活动：等同 caffeinate -u，可把已经休眠的显示器唤醒。
    IOPMAssertionDeclareUserActivity(CFSTR("WinMacRemote"), kIOPMUserActiveLocal, NULL);
    if (gDisplayAssertion == 0) {
        IOReturn result = IOPMAssertionCreateWithName(
            kIOPMAssertionTypePreventUserIdleDisplaySleep, kIOPMAssertionLevelOn,
            CFSTR("WinMacRemote"), &gDisplayAssertion);
        if (result != kIOReturnSuccess) {
            gDisplayAssertion = 0;
            return false;
        }
    }
    return true;
}
