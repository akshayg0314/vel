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

//
// C++ SDK for VEL field-binding plugins (header-only, depends only on the C header and the
// standard library).
//
// Writing a plugin for another S-CORE module (Persistency, Logging, Time, ...):
//
//   1. Derive a class from vel::sdk::FieldBindingProvider and implement the module's native
//      source access. Return RAW native values only; enum conversion is done by the shared
//      ConfigDrivenStateMapper from the RawEvidenceSchema.
//   2. Write one factory `std::unique_ptr<FieldBindingProvider> Make(const Settings&, std::string& error)`.
//   3. Add `VEL_DEFINE_PLUGIN(Make)` in one .cpp file. It defines the three exported C symbols
//      and guarantees that no C++ exception crosses the plugin boundary.
//
// The collector config selects the library through fieldBindingProvider.plugin; nothing in the
// VEL core changes.
//
#ifndef VEL_PLUGIN_SDK_HPP
#define VEL_PLUGIN_SDK_HPP

#include <cstdint>
#include <cstdlib>
#include <cstring>
#include <exception>
#include <functional>
#include <map>
#include <memory>
#include <optional>
#include <string>
#include <string_view>
#include <vector>

#include "vel/plugin_abi.h"

namespace vel
{
namespace sdk
{

/// Sink for structured plugin logs (forwarded to the host's logger).
class Logger
{
  public:
    Logger() = default;
    Logger(VelLogFn fn, void* user) : fn_(fn), user_(user) {}

    void Log(std::int32_t level, const std::string& event, const std::string& message) const
    {
        if (fn_ != nullptr)
        {
            fn_(user_, level, event.c_str(), message.c_str());
        }
    }
    void Debug(const std::string& event, const std::string& message) const { Log(VEL_LOG_DEBUG, event, message); }
    void Info(const std::string& event, const std::string& message) const { Log(VEL_LOG_INFO, event, message); }
    void Warn(const std::string& event, const std::string& message) const { Log(VEL_LOG_WARN, event, message); }
    void Error(const std::string& event, const std::string& message) const { Log(VEL_LOG_ERROR, event, message); }

  private:
    VelLogFn fn_{nullptr};
    void* user_{nullptr};
};

/// plugin.settings plus the host-provided `vel.*` values.
struct Settings
{
    std::map<std::string, std::string> values;
    Logger log;

    std::string Get(const std::string& key, const std::string& fallback = "") const
    {
        const auto it = values.find(key);
        return it == values.end() ? fallback : it->second;
    }
};

/// Failure of FieldBindingProvider::Start().
struct StartError
{
    std::uint16_t code{VEL_ERR_INTERNAL};
    std::string message;
};

/// IStateFieldBindingProvider for C++ plugins.
///
/// Consistency contract for push-based sources: every event becomes ONE immutable snapshot.
/// BeginCycle() latches the oldest pending snapshot and every ReadField() of that cycle reads
/// from it, so a raw record never mixes two events.
class FieldBindingProvider
{
  public:
    virtual ~FieldBindingProvider() = default;

    virtual std::vector<std::string> FieldNames() const = 0;
    /// Raw native value from the latched snapshot; std::nullopt if absent.
    virtual std::optional<std::string> ReadField(std::string_view name) const = 0;
    /// Register the push callback (any thread). Return false for a pull-only source.
    virtual bool Subscribe(std::function<void()> on_update)
    {
        (void)on_update;
        return false;
    }
    /// Connect to the source. std::nullopt = success. If it fails, the host calls Stop() once to
    /// release anything the failed attempt acquired, and may then call Start() again.
    virtual std::optional<StartError> Start() = 0;
    /// Release what Start() acquired. The host calls it at most once per Start() and never after
    /// destroy; destroying the provider does not call it. It need not be idempotent.
    virtual void Stop() = 0;
    /// Latch the oldest pending snapshot; false if nothing is pending. An exception thrown here
    /// is reported to the host as a failure (VEL_BEGIN_CYCLE_FAILED), not as "nothing pending".
    virtual bool BeginCycle() = 0;
    virtual bool HasPending() const = 0;
    virtual std::uint64_t TakeDroppedEvents() = 0;
    virtual std::uint64_t ReceivedEvents() const = 0;
};

using Factory = std::unique_ptr<FieldBindingProvider> (*)(const Settings& settings, std::string& error);

namespace detail
{

struct Holder
{
    std::unique_ptr<FieldBindingProvider> provider;
    std::function<void()> on_update;
};

inline char* Dup(const std::string& text)
{
    char* out = static_cast<char*>(std::malloc(text.size() + 1));
    if (out != nullptr)
    {
        std::memcpy(out, text.c_str(), text.size() + 1);
    }
    return out;
}

inline void WriteError(char* buffer, std::size_t len, const std::string& message)
{
    if (buffer == nullptr || len == 0)
    {
        return;
    }
    const std::size_t count = message.size() < len - 1 ? message.size() : len - 1;
    std::memcpy(buffer, message.data(), count);
    buffer[count] = '\0';
}

inline Holder& H(void* ctx) { return *static_cast<Holder*>(ctx); }

/// Run `fn`, converting any exception into `fallback` so nothing unwinds across the C boundary.
template <typename T, typename F>
T Guard(T fallback, F&& fn) noexcept
{
    try
    {
        return fn();
    }
    catch (...)
    {
        return fallback;
    }
}

inline VelBindingProviderV1* MakeTable(std::unique_ptr<FieldBindingProvider> provider)
{
    auto* holder = new Holder{std::move(provider), {}};
    auto* table = new VelBindingProviderV1{};
    table->abi_version = VEL_PLUGIN_ABI_VERSION;
    table->ctx = holder;
    table->field_count = [](void* ctx) -> std::size_t {
        return Guard<std::size_t>(0, [&] { return H(ctx).provider->FieldNames().size(); });
    };
    table->field_name = [](void* ctx, std::size_t index) -> char* {
        return Guard<char*>(nullptr, [&]() -> char* {
            const auto names = H(ctx).provider->FieldNames();
            return index < names.size() ? Dup(names[index]) : nullptr;
        });
    };
    table->read_field = [](void* ctx, const char* name) -> char* {
        return Guard<char*>(nullptr, [&]() -> char* {
            if (name == nullptr)
            {
                return nullptr;
            }
            const auto value = H(ctx).provider->ReadField(name);
            return value.has_value() ? Dup(*value) : nullptr;
        });
    };
    table->subscribe = [](void* ctx, VelUpdateFn cb, void* user) -> std::int32_t {
        return Guard<std::int32_t>(0, [&]() -> std::int32_t {
            auto& h = H(ctx);
            if (cb == nullptr)
            {
                h.provider->Subscribe({});
                return 0;
            }
            return h.provider->Subscribe([cb, user] { cb(user); }) ? 1 : 0;
        });
    };
    table->start = [](void* ctx, char* error, std::size_t error_len) -> std::uint16_t {
        return Guard<std::uint16_t>(VEL_ERR_INTERNAL, [&]() -> std::uint16_t {
            const auto failure = H(ctx).provider->Start();
            if (!failure.has_value())
            {
                return 0;
            }
            WriteError(error, error_len, failure->message);
            return failure->code == 0 ? static_cast<std::uint16_t>(VEL_ERR_INTERNAL) : failure->code;
        });
    };
    table->stop = [](void* ctx) { Guard<int>(0, [&] { H(ctx).provider->Stop(); return 0; }); };
    table->begin_cycle = [](void* ctx) -> std::int32_t {
        // An exception is reported as a failure, not as "nothing pending".
        return Guard<std::int32_t>(VEL_BEGIN_CYCLE_FAILED, [&] { return H(ctx).provider->BeginCycle() ? 1 : 0; });
    };
    table->has_pending = [](void* ctx) -> std::int32_t {
        return Guard<std::int32_t>(0, [&] { return H(ctx).provider->HasPending() ? 1 : 0; });
    };
    table->take_dropped_events = [](void* ctx) -> std::uint64_t {
        return Guard<std::uint64_t>(0, [&] { return H(ctx).provider->TakeDroppedEvents(); });
    };
    table->received_events = [](void* ctx) -> std::uint64_t {
        return Guard<std::uint64_t>(0, [&] { return H(ctx).provider->ReceivedEvents(); });
    };
    table->free_string = [](char* s) { std::free(s); };
    return table;
}

inline VelBindingProviderV1* Create(Factory factory, const VelPluginSettings* raw, char* error, std::size_t error_len) noexcept
{
    try
    {
        Settings settings;
        if (raw != nullptr)
        {
            for (std::size_t i = 0; i < raw->count; ++i)
            {
                const VelKeyValue& entry = raw->entries[i];
                if (entry.key == nullptr || entry.value == nullptr)
                {
                    WriteError(error, error_len, "plugin settings contain a NULL entry");
                    return nullptr;
                }
                settings.values[entry.key] = entry.value;
            }
            settings.log = Logger(raw->log, raw->log_user);
        }
        std::string reason;
        auto provider = factory(settings, reason);
        if (!provider)
        {
            WriteError(error, error_len, reason.empty() ? "plugin factory returned no provider" : reason);
            return nullptr;
        }
        return MakeTable(std::move(provider));
    }
    catch (const std::exception& e)
    {
        WriteError(error, error_len, std::string("exception while creating the provider: ") + e.what());
    }
    catch (...)
    {
        WriteError(error, error_len, "unknown exception while creating the provider");
    }
    return nullptr;
}

inline void Destroy(VelBindingProviderV1* table) noexcept
{
    if (table == nullptr)
    {
        return;
    }
    try
    {
        auto* holder = static_cast<Holder*>(table->ctx);
        // The host owns Stop(): it calls it at most once per Start() (also after a failed
        // Start()) before destroying the provider. Destroying must not stop a second time.
        delete holder;
    }
    catch (...)
    {
    }
    delete table;
}

}  // namespace detail
}  // namespace sdk
}  // namespace vel

/// Define the three exported symbols of a plugin around `factory`.
#define VEL_DEFINE_PLUGIN(factory)                                                                              \
    extern "C" __attribute__((visibility("default"))) std::int32_t vel_plugin_abi_version(void)                \
    {                                                                                                           \
        return VEL_PLUGIN_ABI_VERSION;                                                                          \
    }                                                                                                           \
    extern "C" __attribute__((visibility("default"))) VelBindingProviderV1* vel_plugin_create_binding_provider( \
        const VelPluginSettings* settings, char* error, std::size_t error_len)                                  \
    {                                                                                                           \
        return vel::sdk::detail::Create(factory, settings, error, error_len);                                   \
    }                                                                                                           \
    extern "C" __attribute__((visibility("default"))) void vel_plugin_destroy_binding_provider(                 \
        VelBindingProviderV1* provider)                                                                         \
    {                                                                                                           \
        vel::sdk::detail::Destroy(provider);                                                                    \
    }

#endif  // VEL_PLUGIN_SDK_HPP
