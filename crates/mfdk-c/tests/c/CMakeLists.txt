# The C tests of libmfdk, built against an installed prefix:
#   cmake -S crates/mfdk-c/tests/c -B build -DCMAKE_PREFIX_PATH=<prefix>
cmake_minimum_required(VERSION 3.25)
project(mfdk_c_tests C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
add_compile_options(-Wall -Wextra -Werror -ffp-contract=off)
if(CMAKE_C_COMPILER_ID STREQUAL "Clang" AND CMAKE_C_COMPILER_VERSION VERSION_GREATER_EQUAL 20)
  add_compile_options(-Wfunction-effects)
endif()

set(repo "${CMAKE_CURRENT_SOURCE_DIR}/../../../..")
find_package(mfdk 0 CONFIG REQUIRED)
find_package(PkgConfig REQUIRED)
pkg_check_modules(mfdk_pc REQUIRED IMPORTED_TARGET mfdk)

enable_testing()

add_library(tcgen STATIC tcgen.c)
target_link_libraries(tcgen PUBLIC mfdk::mfdk)

add_executable(describe_test describe_test.c)
target_link_libraries(describe_test tcgen)
add_test(NAME describe COMMAND describe_test "${repo}/examples/timecode/mfdk.descriptor.json")

add_executable(abi_test abi_test.c)
target_link_libraries(abi_test tcgen)
add_test(NAME abi COMMAND abi_test)

add_executable(sigpipe_test sigpipe_test.c)
target_link_libraries(sigpipe_test tcgen)
add_test(NAME sigpipe COMMAND sigpipe_test)

# The same function through the runtime, linked by pkg-config.
add_executable(run_tcgen run_tcgen.c tcgen.c)
target_link_libraries(run_tcgen PkgConfig::mfdk_pc)
add_test(NAME run_describe
  COMMAND ${CMAKE_COMMAND} -DPROG=$<TARGET_FILE:run_tcgen>
    -DWANT=${repo}/examples/timecode/mfdk.descriptor.json
    -P ${CMAKE_CURRENT_SOURCE_DIR}/run_describe.cmake)

add_library(tcgen_hard_rt OBJECT tcgen.c)
target_compile_definitions(tcgen_hard_rt PRIVATE TCGEN_HARD_RT)
target_link_libraries(tcgen_hard_rt mfdk::mfdk)

# clang 20 and later check MFDK_NONBLOCKING: a process that allocates
# does not compile.
if(CMAKE_C_COMPILER_ID STREQUAL "Clang" AND CMAKE_C_COMPILER_VERSION VERSION_GREATER_EQUAL 20)
  get_target_property(mfdk_include mfdk::mfdk INTERFACE_INCLUDE_DIRECTORIES)
  add_test(NAME nonblocking
    COMMAND ${CMAKE_C_COMPILER} -fsyntax-only -Werror -Wfunction-effects -I${mfdk_include}
      ${CMAKE_CURRENT_SOURCE_DIR}/blocking_process.c)
  # The compile fails, and for the call process makes, not for any other
  # error: CTest takes this diagnostic in place of the exit code.
  set_tests_properties(nonblocking PROPERTIES
    PASS_REGULAR_EXPRESSION "must not call non-'nonblocking' function 'malloc'")
endif()
