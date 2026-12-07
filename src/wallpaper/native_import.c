/* Same-device VA surface import. No decoded pixels cross the CPU here.
 * Rust owns the submission lifetime and calls destroy only after its fence. */
#include <gst/va/gstva.h>
#include <va/va_drmcommon.h>
#include <vulkan/vulkan.h>
#include <drm_fourcc.h>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <string.h>
#include <unistd.h>

typedef struct {
    VkDevice device;
    GstBuffer *source;
    VkImage images[2];
    VkDeviceMemory memory[2];
    uint32_t width, height;
} NativeImport;

int native_va_buffer(GstBuffer *buffer) {
    if (gst_buffer_n_memory(buffer) != 1)
        return 0;
    GstMemory *memory = gst_buffer_peek_memory(buffer, 0);
    return memory->allocator && GST_IS_VA_ALLOCATOR(memory->allocator);
}

/* Different GstBuffer/GstMemory wrappers may name the same VA surface. */
int native_va_identity(GstBuffer *buffer, uintptr_t *display_id, uint32_t *surface_id) {
    if (!native_va_buffer(buffer)) return 0;
    GstVaDisplay *display = gst_va_buffer_peek_display(buffer);
    VASurfaceID surface = gst_va_buffer_get_surface(buffer);
    if (!display || surface == VA_INVALID_SURFACE) return 0;
    *display_id = (uintptr_t)gst_va_display_get_va_dpy(display);
    *surface_id = surface;
    return 1;
}

/* Run on the source worker before publishing a native frame. Never fall back
 * to an unbounded vaSyncSurface, or map a surface whose readiness timed out.
 * An unsupported timed-wait API keeps the pre-existing mapped path. */
int native_va_ready(GstBuffer *buffer) {
    GstVaDisplay *display = gst_va_buffer_peek_display(buffer);
    if (!display) return 0;
    VASurfaceID surface = gst_va_buffer_get_surface(buffer);
    if (surface == VA_INVALID_SURFACE) return -1;
    VAStatus status = vaSyncSurface2(gst_va_display_get_va_dpy(display), surface,
                                   500 * GST_MSECOND);
    if (status == VA_STATUS_ERROR_UNIMPLEMENTED) return 0;
    if (status != VA_STATUS_SUCCESS)
        g_printerr("genkan wallpaper: VA surface readiness failed: %s (status %d)\n",
                   vaErrorStr(status), status);
    return status == VA_STATUS_SUCCESS ? 1 : -1;
}

/* Vendor identity alone is insufficient on machines with two AMD devices.
 * Only DRM-backed VA displays on the importer's exact render node qualify. */
static int same_device(VkPhysicalDevice physical, GstVaDisplay *display) {
    if (!GST_IS_VA_DISPLAY_DRM(display)) return 0;
    gchar *path = NULL;
    g_object_get(display, "path", &path, NULL);
    struct stat node;
    int valid = path && stat(path, &node) == 0 && S_ISCHR(node.st_mode);
    g_free(path);
    if (!valid) return 0;
    VkPhysicalDeviceDrmPropertiesEXT drm = {
        .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DRM_PROPERTIES_EXT,
    };
    VkPhysicalDeviceProperties2 properties = {
        .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2, .pNext = &drm,
    };
    vkGetPhysicalDeviceProperties2(physical, &properties);
    return drm.hasRender && major(node.st_rdev) == drm.renderMajor &&
           minor(node.st_rdev) == drm.renderMinor;
}

void native_import_destroy(NativeImport *value) {
    if (!value) return;
    for (unsigned i = 0; i < 2; i++) {
        if (value->images[i]) vkDestroyImage(value->device, value->images[i], NULL);
        if (value->memory[i]) vkFreeMemory(value->device, value->memory[i], NULL);
    }
    if (value->source) gst_buffer_unref(value->source);
    g_free(value);
}

static uint32_t memory_type(VkPhysicalDevice physical, uint32_t bits,
                            VkMemoryPropertyFlags flags) {
    VkPhysicalDeviceMemoryProperties properties;
    vkGetPhysicalDeviceMemoryProperties(physical, &properties);
    for (uint32_t i = 0; i < properties.memoryTypeCount; i++)
        if ((bits & (1u << i)) &&
            (properties.memoryTypes[i].propertyFlags & flags) == flags) return i;
    return UINT32_MAX;
}

/* Coherent host-visible local memory is initialized before wgpu takes
 * ownership, without any raw queue submission or pending initialization.
 * Unsupported memory types keep ordinary uploads instead. */
int native_storage_buffer(VkPhysicalDevice physical, VkDevice device, uint64_t size,
                           VkBuffer *buffer, VkDeviceMemory *memory) {
    *buffer = VK_NULL_HANDLE;
    *memory = VK_NULL_HANDLE;
    if (!size || size > 64 * 1024 * 1024) return 0;
    VkBufferCreateInfo info = {
        .sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO, .size = size,
        .usage = VK_BUFFER_USAGE_TRANSFER_DST_BIT | VK_BUFFER_USAGE_STORAGE_BUFFER_BIT,
        .sharingMode = VK_SHARING_MODE_EXCLUSIVE,
    };
    if (vkCreateBuffer(device, &info, NULL, buffer) != VK_SUCCESS) return 0;
    VkMemoryRequirements req;
    vkGetBufferMemoryRequirements(device, *buffer, &req);
    if (req.size < size || req.size > 64 * 1024 * 1024) goto fail;
    uint32_t type = memory_type(physical, req.memoryTypeBits,
        VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT | VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT |
        VK_MEMORY_PROPERTY_HOST_COHERENT_BIT);
    if (type == UINT32_MAX) goto fail;
    VkMemoryAllocateInfo allocation = {
        .sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
        .allocationSize = req.size, .memoryTypeIndex = type,
    };
    if (vkAllocateMemory(device, &allocation, NULL, memory) != VK_SUCCESS) goto fail;
    if (vkBindBufferMemory(device, *buffer, *memory, 0) != VK_SUCCESS) goto fail;
    void *mapped = NULL;
    if (vkMapMemory(device, *memory, 0, size, 0, &mapped) != VK_SUCCESS) goto fail;
    memset(mapped, 0, size);
    vkUnmapMemory(device, *memory);
    return 1;
fail:
    vkDestroyBuffer(device, *buffer, NULL);
    if (*memory) vkFreeMemory(device, *memory, NULL);
    *buffer = VK_NULL_HANDLE; *memory = VK_NULL_HANDLE;
    return 0;
}

NativeImport *native_import_create(VkPhysicalDevice physical, VkDevice device,
                                  GstBuffer *buffer, uint32_t width, uint32_t height) {
    if (!native_va_buffer(buffer)) return NULL;
    GstVaDisplay *display = gst_va_buffer_peek_display(buffer);
    if (!display || !same_device(physical, display)) return NULL;
    VADisplay va = gst_va_display_get_va_dpy(display);
    VASurfaceID surface = gst_va_buffer_get_surface(buffer);
    if (surface == VA_INVALID_SURFACE) return NULL;
    /* The retained, immutable source was synchronized before publication. */
    VADRMPRIMESurfaceDescriptor desc = {0};
    if (vaExportSurfaceHandle(va, surface, VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2,
        VA_EXPORT_SURFACE_READ_ONLY | VA_EXPORT_SURFACE_SEPARATE_LAYERS, &desc) != VA_STATUS_SUCCESS)
        return NULL;
    NativeImport *value = g_new0(NativeImport, 1);
    value->device = device;
    value->source = gst_buffer_ref(buffer);
    value->width = width; value->height = height;
    PFN_vkGetMemoryFdPropertiesKHR fd_properties =
        (PFN_vkGetMemoryFdPropertiesKHR) vkGetDeviceProcAddr(device, "vkGetMemoryFdPropertiesKHR");
    if (!fd_properties || desc.num_layers != 2 || !desc.num_objects || desc.num_objects > 2 ||
        desc.width < width || desc.height < height || (desc.width | desc.height) & 1)
        goto fail;
    uint64_t exported_bytes = 0;
    for (unsigned i = 0; i < desc.num_objects; i++) exported_bytes += desc.objects[i].size;
    if (exported_bytes > 128 * 1024 * 1024) goto fail;
    for (unsigned p = 0; p < 2; p++) {
        unsigned object = desc.layers[p].object_index[0];
        if (desc.layers[p].num_planes != 1 || object >= desc.num_objects ||
            desc.layers[p].drm_format != (p ? DRM_FORMAT_GR1616 : DRM_FORMAT_R16)) goto fail;
        VkFormat format = p ? VK_FORMAT_R16G16_UNORM : VK_FORMAT_R16_UNORM;
        VkPhysicalDeviceImageDrmFormatModifierInfoEXT modifier = {
            .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_IMAGE_DRM_FORMAT_MODIFIER_INFO_EXT,
            .drmFormatModifier = desc.objects[object].drm_format_modifier,
            .sharingMode = VK_SHARING_MODE_EXCLUSIVE,
        };
        VkPhysicalDeviceExternalImageFormatInfo external = {
            .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_EXTERNAL_IMAGE_FORMAT_INFO,
            .pNext = &modifier, .handleType = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT,
        };
        VkPhysicalDeviceImageFormatInfo2 query = {
            .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_IMAGE_FORMAT_INFO_2,
            .pNext = &external, .format = format, .type = VK_IMAGE_TYPE_2D,
            .tiling = VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT, .usage = VK_IMAGE_USAGE_TRANSFER_SRC_BIT,
        };
        VkExternalImageFormatProperties properties = {
            .sType = VK_STRUCTURE_TYPE_EXTERNAL_IMAGE_FORMAT_PROPERTIES,
        };
        VkImageFormatProperties2 supported = {
            .sType = VK_STRUCTURE_TYPE_IMAGE_FORMAT_PROPERTIES_2, .pNext = &properties,
        };
        if (vkGetPhysicalDeviceImageFormatProperties2(physical, &query, &supported) != VK_SUCCESS ||
            !(properties.externalMemoryProperties.externalMemoryFeatures & VK_EXTERNAL_MEMORY_FEATURE_IMPORTABLE_BIT)) goto fail;
        VkSubresourceLayout plane = {
            .offset = desc.layers[p].offset[0], .rowPitch = desc.layers[p].pitch[0],
        };
        VkImageDrmFormatModifierExplicitCreateInfoEXT layout = {
            .sType = VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_EXPLICIT_CREATE_INFO_EXT,
            .drmFormatModifier = desc.objects[object].drm_format_modifier,
            .drmFormatModifierPlaneCount = 1, .pPlaneLayouts = &plane,
        };
        VkExternalMemoryImageCreateInfo memory_info = {
            .sType = VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO, .pNext = &layout,
            .handleTypes = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT,
        };
        VkImageCreateInfo image = {
            .sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO, .pNext = &memory_info,
            .imageType = VK_IMAGE_TYPE_2D, .format = format,
            .extent = {desc.width / (p ? 2 : 1), desc.height / (p ? 2 : 1), 1},
            .mipLevels = 1, .arrayLayers = 1, .samples = VK_SAMPLE_COUNT_1_BIT,
            .tiling = VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT,
            .usage = VK_IMAGE_USAGE_TRANSFER_SRC_BIT, .sharingMode = VK_SHARING_MODE_EXCLUSIVE,
            .initialLayout = VK_IMAGE_LAYOUT_UNDEFINED,
        };
        if (vkCreateImage(device, &image, NULL, &value->images[p]) != VK_SUCCESS) goto fail;
        VkMemoryRequirements req;
        vkGetImageMemoryRequirements(device, value->images[p], &req);
        VkMemoryFdPropertiesKHR fd_info = {.sType = VK_STRUCTURE_TYPE_MEMORY_FD_PROPERTIES_KHR};
        if (fd_properties(device, VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT,
            desc.objects[object].fd, &fd_info) != VK_SUCCESS) goto fail;
        uint32_t type = memory_type(physical, req.memoryTypeBits & fd_info.memoryTypeBits, 0);
        if (type == UINT32_MAX || req.size > desc.objects[object].size) goto fail;
        int fd = dup(desc.objects[object].fd);
        if (fd < 0) goto fail;
        VkMemoryDedicatedAllocateInfo dedicated = {
            .sType = VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO, .image = value->images[p],
        };
        VkImportMemoryFdInfoKHR import = {
            .sType = VK_STRUCTURE_TYPE_IMPORT_MEMORY_FD_INFO_KHR, .pNext = &dedicated,
            .handleType = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT, .fd = fd,
        };
        VkMemoryAllocateInfo allocation = {
            .sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO, .pNext = &import,
            .allocationSize = desc.objects[object].size, .memoryTypeIndex = type,
        };
        if (vkAllocateMemory(device, &allocation, NULL, &value->memory[p]) != VK_SUCCESS) {
            close(fd); goto fail;
        }
        if (vkBindImageMemory(device, value->images[p], value->memory[p], 0) != VK_SUCCESS) goto fail;
    }
    for (unsigned i = 0; i < desc.num_objects; i++) close(desc.objects[i].fd);
    return value;
fail:
    for (unsigned i = 0; i < MIN(desc.num_objects, 4); i++) close(desc.objects[i].fd);
    native_import_destroy(value);
    return NULL;
}

void native_import_record(NativeImport *value, VkCommandBuffer command, uint32_t family,
                          VkBuffer y, VkBuffer uv, uint32_t y_stride, uint32_t uv_stride) {
    VkBuffer buffers[] = {y, uv};
    uint32_t strides[] = {y_stride, uv_stride};
    /* The native excursion is balanced around wgpu's STORAGE_READ state.
     * Do not mix deferred wgpu transitions/clears with immediate raw commands. */
    VkMemoryBarrier initialized = {
        .sType = VK_STRUCTURE_TYPE_MEMORY_BARRIER,
        .srcAccessMask = VK_ACCESS_SHADER_READ_BIT | VK_ACCESS_TRANSFER_WRITE_BIT,
        .dstAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT,
    };
    vkCmdPipelineBarrier(command, VK_PIPELINE_STAGE_ALL_COMMANDS_BIT, VK_PIPELINE_STAGE_TRANSFER_BIT,
                         0, 1, &initialized, 0, NULL, 0, NULL);
    for (unsigned p = 0; p < 2; p++) {
        VkImageMemoryBarrier barrier = {
            .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
            .dstAccessMask = VK_ACCESS_TRANSFER_READ_BIT,
            .oldLayout = VK_IMAGE_LAYOUT_GENERAL, .newLayout = VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
            .srcQueueFamilyIndex = VK_QUEUE_FAMILY_FOREIGN_EXT, .dstQueueFamilyIndex = family,
            .image = value->images[p], .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1},
        };
        vkCmdPipelineBarrier(command, VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT, VK_PIPELINE_STAGE_TRANSFER_BIT,
                             0, 0, NULL, 0, NULL, 1, &barrier);
        VkBufferImageCopy copy = {
            .bufferRowLength = strides[p] / (p ? 4 : 2),
            .imageSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1},
            .imageExtent = {value->width / (p ? 2 : 1), value->height / (p ? 2 : 1), 1},
        };
        vkCmdCopyImageToBuffer(command, value->images[p], VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                              buffers[p], 1, &copy);
        barrier.srcAccessMask = VK_ACCESS_TRANSFER_READ_BIT; barrier.dstAccessMask = 0;
        barrier.oldLayout = VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL; barrier.newLayout = VK_IMAGE_LAYOUT_GENERAL;
        barrier.srcQueueFamilyIndex = family; barrier.dstQueueFamilyIndex = VK_QUEUE_FAMILY_FOREIGN_EXT;
        vkCmdPipelineBarrier(command, VK_PIPELINE_STAGE_TRANSFER_BIT, VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT,
                             0, 0, NULL, 0, NULL, 1, &barrier);
    }
    VkMemoryBarrier converted = {
        .sType = VK_STRUCTURE_TYPE_MEMORY_BARRIER,
        .srcAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT,
        .dstAccessMask = VK_ACCESS_SHADER_READ_BIT,
    };
    vkCmdPipelineBarrier(command, VK_PIPELINE_STAGE_TRANSFER_BIT, VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
                         0, 1, &converted, 0, NULL, 0, NULL);
}
