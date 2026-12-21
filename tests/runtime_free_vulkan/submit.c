#define _GNU_SOURCE
#include <dlfcn.h>
#include <stdlib.h>
#include <string.h>
#include <vulkan/vulkan_core.h>

// Linux test probe only. Forward the SDK call and submit through the real
// loader. Do not replace the application's callback or invoke it directly.
static _Thread_local PFN_vkGetInstanceProcAddr lookup;
static _Thread_local PFN_vkCreateDebugUtilsMessengerEXT create;
static _Thread_local VkInstance owner;

static VKAPI_ATTR VkResult VKAPI_CALL observe(VkInstance instance,
    const VkDebugUtilsMessengerCreateInfoEXT *info,
    const VkAllocationCallbacks *alloc, VkDebugUtilsMessengerEXT *out) {
    if (!create || !owner || owner != instance) abort();
    VkResult result = create(instance,info,alloc,out);
    if (result == VK_SUCCESS) {
        PFN_vkSubmitDebugUtilsMessageEXT submit = (PFN_vkSubmitDebugUtilsMessageEXT)
            lookup(instance,"vkSubmitDebugUtilsMessageEXT");
        if (!submit || !*out) abort();
        VkDebugUtilsMessengerCallbackDataEXT data = {
            .sType=VK_STRUCTURE_TYPE_DEBUG_UTILS_MESSENGER_CALLBACK_DATA_EXT,
            .pMessageIdName="coil-smoke", .pMessage="Coil debug delivery check"
        };
        submit(instance,VK_DEBUG_UTILS_MESSAGE_SEVERITY_WARNING_BIT_EXT,
               VK_DEBUG_UTILS_MESSAGE_TYPE_GENERAL_BIT_EXT,&data);
    }
    return result;
}

VKAPI_ATTR PFN_vkVoidFunction VKAPI_CALL vkGetInstanceProcAddr(VkInstance instance,const char *name) {
    lookup=(PFN_vkGetInstanceProcAddr)dlsym(RTLD_NEXT,"vkGetInstanceProcAddr");
    if (!lookup) abort();
    PFN_vkVoidFunction ptr=lookup(instance,name);
    if (ptr && instance && !strcmp(name,"vkCreateDebugUtilsMessengerEXT")) {
        create=(PFN_vkCreateDebugUtilsMessengerEXT)ptr;
        owner=instance;
        return (PFN_vkVoidFunction)observe;
    }
    return ptr;
}
