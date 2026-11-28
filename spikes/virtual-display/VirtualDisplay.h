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

#endif /* VirtualDisplay_h */
