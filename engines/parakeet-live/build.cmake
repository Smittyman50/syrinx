# Adds parakeet-live to parakeet.cpp's own build, without changing anything there:
#   cmake -S parakeet.cpp -B build -DCMAKE_PROJECT_parakeet_cpp_INCLUDE=/path/to/engines/parakeet-live/build.cmake
#   cmake --build build --target parakeet-live
# parakeet.cpp reads this before it has any targets, so the work waits until it's done.
cmake_minimum_required(VERSION 3.19)
set(PARAKEET_LIVE_DIR ${CMAKE_CURRENT_LIST_DIR})

function(add_parakeet_live)
  find_package(Threads REQUIRED)
  add_executable(parakeet-live ${PARAKEET_LIVE_DIR}/main.cpp)
  # httplib.h comes with parakeet.cpp's own server.
  target_include_directories(parakeet-live PRIVATE ${CMAKE_SOURCE_DIR}/src ${CMAKE_SOURCE_DIR}/examples/server)
  target_link_libraries(parakeet-live PRIVATE parakeet Threads::Threads)
endfunction()
cmake_language(DEFER CALL add_parakeet_live)
