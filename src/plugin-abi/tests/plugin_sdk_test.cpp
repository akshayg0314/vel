// Copyright (c) 2026 Contributors to the Eclipse Foundation
// SPDX-License-Identifier: Apache-2.0

#include "vel/plugin_sdk.hpp"

#include <cassert>
#include <cstddef>
#include <cstring>
#include <optional>
#include <stdexcept>
#include <string>
#include <string_view>
#include <vector>

namespace
{

int g_stop_calls = 0;
bool g_throw_in_begin_cycle = false;

class TestProvider final : public vel::sdk::FieldBindingProvider
{
  public:
    std::vector<std::string> FieldNames() const override { return {"run_target"}; }

    std::optional<std::string> ReadField(std::string_view name) const override
    {
        return name == "run_target" ? std::optional<std::string>{"Running"} : std::nullopt;
    }

    bool Subscribe(std::function<void()> on_update) override
    {
        on_update_ = std::move(on_update);
        return true;
    }

    std::optional<vel::sdk::StartError> Start() override
    {
        return vel::sdk::StartError{VEL_ERR_TIMEOUT, "source timed out"};
    }

    void Stop() override { ++g_stop_calls; }
    bool BeginCycle() override
    {
        if (g_throw_in_begin_cycle) throw std::runtime_error("begin cycle failed");
        return true;
    }
    bool HasPending() const override { return true; }
    std::uint64_t TakeDroppedEvents() override { return 3; }
    std::uint64_t ReceivedEvents() const override { return 7; }

    void TriggerUpdate()
    {
        if (on_update_) on_update_();
    }

  private:
    std::function<void()> on_update_;
};

std::unique_ptr<vel::sdk::FieldBindingProvider> Make(
    const vel::sdk::Settings& settings,
    std::string& error)
{
    assert(settings.Get("vel.resource_id") == "node-1");
    error.clear();
    return std::make_unique<TestProvider>();
}

}  // namespace

int main()
{
    VelPluginSettings raw{};
    VelKeyValue entry{"vel.resource_id", "node-1"};
    raw.count = 1;
    raw.entries = &entry;

    char reason[64] = {};
    VelBindingProviderV1* table = vel::sdk::detail::Create(Make, &raw, reason, sizeof(reason));
    assert(table != nullptr);
    assert(table->abi_version == VEL_PLUGIN_ABI_VERSION);
    assert(table->ctx != nullptr);

    assert(table->field_count(table->ctx) == 1);
    char* name = table->field_name(table->ctx, 0);
    assert(name != nullptr);
    assert(std::strcmp(name, "run_target") == 0);
    table->free_string(name);

    char* value = table->read_field(table->ctx, "run_target");
    assert(value != nullptr);
    assert(std::strcmp(value, "Running") == 0);
    table->free_string(value);
    assert(table->read_field(table->ctx, "missing") == nullptr);

    int update_count = 0;
    VelUpdateFn callback = [](void* user) { ++*static_cast<int*>(user); };
    assert(table->subscribe(table->ctx, callback, &update_count) == 1);

    char start_error[64] = {};
    assert(table->start(table->ctx, start_error, sizeof(start_error)) == VEL_ERR_TIMEOUT);
    assert(std::strcmp(start_error, "source timed out") == 0);

    assert(table->begin_cycle(table->ctx) == 1);
    // An exception is a failure, not "nothing pending".
    g_throw_in_begin_cycle = true;
    assert(table->begin_cycle(table->ctx) == VEL_BEGIN_CYCLE_FAILED);
    g_throw_in_begin_cycle = false;
    assert(table->has_pending(table->ctx) == 1);
    assert(table->take_dropped_events(table->ctx) == 3);
    assert(table->received_events(table->ctx) == 7);

    table->stop(table->ctx);
    assert(g_stop_calls == 1);
    // Destroying must not stop a second time: the host owns Stop().
    vel::sdk::detail::Destroy(table);
    assert(g_stop_calls == 1);
    return 0;
}
