/*******************************************************************************
 * Copyright (c) 2026 Contributors to the Eclipse Foundation
 *
 * See the NOTICE file(s) distributed with this work for additional
 * information regarding copyright ownership.
 *
 * This program and the accompanying materials are made available under the
 * terms of the Apache License Version 2.0 which is available at
 * https://www.apache.org/licenses/LICENSE-2.0
 *
 * SPDX-License-Identifier: Apache-2.0
 ******************************************************************************/

/*
 * Stable C ABI between the VEL collector core and a field-binding plugin
 * (source-collector-interface-design.md, Sections 3.5 and 3.6).
 *
 * This header is the language-neutral source of truth. The core is written in Rust and loads
 * plugins with dlopen; a plugin may be written in any language that can export C symbols
 * (C++ for the S-CORE module plugins, whose native APIs are C++). A plugin exports exactly:
 *
 *   int32_t vel_plugin_abi_version(void);
 *   VelBindingProviderV1* vel_plugin_create_binding_provider(const VelPluginSettings*, char* error, size_t error_len);
 *   void vel_plugin_destroy_binding_provider(VelBindingProviderV1*);
 *
 * The provider is a table of function pointers, so nothing here depends on a C++ standard
 * library or compiler version. Keep src/plugin-abi/src/lib.rs (Rust mirror) in sync; both
 * sides assert the struct sizes.
 */
#ifndef VEL_PLUGIN_ABI_H
#define VEL_PLUGIN_ABI_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define VEL_PLUGIN_ABI_VERSION 1

#define VEL_PLUGIN_SYMBOL_ABI_VERSION "vel_plugin_abi_version"
#define VEL_PLUGIN_SYMBOL_CREATE_DEFAULT "vel_plugin_create_binding_provider"
#define VEL_PLUGIN_SYMBOL_DESTROY "vel_plugin_destroy_binding_provider"

/* Error codes a plugin reports (collector error categories, Section 5.1). */
#define VEL_ERR_CONFIGURATION 1001
#define VEL_ERR_SOURCE_UNAVAILABLE 1002
#define VEL_ERR_AUTHENTICATION 1003
#define VEL_ERR_TIMEOUT 1004
#define VEL_ERR_SCHEMA_VIOLATION 1005
#define VEL_ERR_NORMALIZATION 1006
#define VEL_ERR_RESOURCE_EXHAUSTION 1007
#define VEL_ERR_INTERNAL 1999

/* begin_cycle result: the plugin failed (exception or panic) and logged the detail through the host
 * logger. The host reports an internal error instead of "nothing pending". It is a new value of the
 * existing int32_t result, so the table layout and VEL_PLUGIN_ABI_VERSION are unchanged. */
#define VEL_BEGIN_CYCLE_FAILED (-1)

/* Log levels for the host log callback. */
#define VEL_LOG_DEBUG 0
#define VEL_LOG_INFO 1
#define VEL_LOG_WARN 2
#define VEL_LOG_ERROR 3

/* Host log sink: plugins log through the host so every line shares one structured format. */
typedef void (*VelLogFn)(void* user, int32_t level, const char* event, const char* message);

/* One plugin.settings entry (NUL-terminated UTF-8, owned by the host, valid during create only). */
typedef struct VelKeyValue {
    const char* key;
    const char* value;
} VelKeyValue;

/*
 * plugin.settings of the collector config plus runtime values the host adds under the reserved
 * "vel." prefix (vel.collector_id, vel.source_ref, vel.resource_id, vel.input_queue_depth, vel.read_timeout_ms).
 * `log` and `log_user` stay valid until the provider is destroyed; the plugin must copy them.
 */
typedef struct VelPluginSettings {
    size_t count;
    const VelKeyValue* entries;
    VelLogFn log;
    void* log_user;
} VelPluginSettings;

/* Invoked (from any thread) by the plugin when a new snapshot is pending. */
typedef void (*VelUpdateFn)(void* user);

/*
 * The provider table (IStateFieldBindingProvider across the plugin boundary). Strings returned
 * by the plugin are allocated by the plugin and released with free_string. Every function must
 * be callable from any thread and must never throw or unwind across this boundary.
 */
typedef struct VelBindingProviderV1 {
    int32_t abi_version;  /* must equal VEL_PLUGIN_ABI_VERSION */
    void* ctx;            /* opaque plugin state passed to every function below */
    size_t (*field_count)(void* ctx);
    char* (*field_name)(void* ctx, size_t index);
    /* Raw native value of a field in the latched snapshot; NULL if the field is absent. */
    char* (*read_field)(void* ctx, const char* name);
    /* 1 = event-driven path registered, 0 = pull-only (callback unused). cb == NULL unregisters. */
    int32_t (*subscribe)(void* ctx, VelUpdateFn cb, void* user);
    /* Connect to the source. 0 = success, otherwise a VEL_ERR_* code and a message in `error`.
     * After a failed start the host calls stop once to release what the attempt acquired and may
     * then call start again. */
    uint16_t (*start)(void* ctx, char* error, size_t error_len);
    /* Called by the host at most once per start, never on a provider that was not started. The
     * destroy function does not call it, so it need not be idempotent. */
    void (*stop)(void* ctx);
    /* Latch the oldest pending snapshot: 1 = latched, 0 = none pending, VEL_BEGIN_CYCLE_FAILED = failed. */
    int32_t (*begin_cycle)(void* ctx);
    int32_t (*has_pending)(void* ctx);
    /* Events dropped (input queue full) since the previous call; resets the counter. */
    uint64_t (*take_dropped_events)(void* ctx);
    /* Events accepted into the input queue since start. */
    uint64_t (*received_events)(void* ctx);
    void (*free_string)(char* s);
} VelBindingProviderV1;

typedef int32_t (*VelAbiVersionFn)(void);
typedef VelBindingProviderV1* (*VelCreateFn)(const VelPluginSettings* settings, char* error, size_t error_len);
typedef void (*VelDestroyFn)(VelBindingProviderV1* provider);

#ifdef __cplusplus
}  /* extern "C" */

#if INTPTR_MAX == INT64_MAX
static_assert(sizeof(VelKeyValue) == 16, "VelKeyValue layout changed: bump VEL_PLUGIN_ABI_VERSION");
static_assert(sizeof(VelPluginSettings) == 32, "VelPluginSettings layout changed: bump VEL_PLUGIN_ABI_VERSION");
static_assert(sizeof(VelBindingProviderV1) == 104, "VelBindingProviderV1 layout changed: bump VEL_PLUGIN_ABI_VERSION");
#endif
#endif

#endif /* VEL_PLUGIN_ABI_H */
