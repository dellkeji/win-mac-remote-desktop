#ifndef VirtualDisplay_h
#define VirtualDisplay_h

#include <stdbool.h>
#include <stdint.h>

/// 用私有类 CGVirtualDisplay 创建一块虚拟显示器。成功返回 displayID，失败返回 0。
uint32_t VDCreateDisplay(const char *name, int width, int height, bool hiDPI, int refreshRate);

/// 销毁并确认从显示器列表里消失。
void VDDestroyDisplay(void);

/// 最近一次错误的可读描述（静态字符串，不需要释放）。
const char *VDLastError(void);

/// 有客户端观看时保持显示器常亮并立即唤醒（enable=true），没有客户端时释放（false）。
/// 无头机/物理屏都没有必要在观看期间让显示器休眠：休眠后 ScreenCaptureKit 会停止出帧，
/// 状态退化成「等待录屏确认」。返回是否成功设置电源断言。
bool VDDisplayKeepAwake(bool enable);

/// 切换一次 CapsLock（通过 IOHIDPostEvent 投递 NX_SYSDEFINED 的 Caps Lock 键事件）。
/// CGEvent 无法合成 CapsLock 状态变化，必须走这条 HID 系统事件路径。返回是否投递成功。
bool VDPostCapsLock(void);

#endif /* VirtualDisplay_h */
